use super::*;

pub(super) fn settlement_at(config: &PaperConfig, clock: &Clock) -> Result<i64> {
    match config.settlement_calendar.get(&clock.session_id) {
        Some(at) if *at >= clock.at_ms => Ok(*at),
        Some(_) => Err(Error::Config(
            "Settlement timestamp precedes trade time".into(),
        )),
        None if config.settlement_required => Err(Error::Config(
            "Trading session has no settlement calendar entry".into(),
        )),
        None => Ok(clock.at_ms),
    }
}
pub(super) fn credit_cash(
    account: &mut PaperAccount,
    amount: Decimal,
    available_at_ms: i64,
    now: i64,
    source: String,
) -> Result<()> {
    if amount < Decimal::ZERO {
        return Err(corrupt("Negative cash credit"));
    }
    if amount.is_zero() {
        return Ok(());
    }
    if available_at_ms <= now {
        account.cash = add(account.cash, amount)?;
    } else {
        if account.pending_cash.len() >= 10000 {
            return Err(corrupt("Pending cash capacity reached"));
        }
        account.pending_cash.push(PendingCash {
            source,
            amount,
            available_at_ms,
        });
    }
    Ok(())
}
pub(super) fn settle_cash(c: &Connection, config: &PaperConfig, at: i64) -> Result<()> {
    for name in config.accounts.keys() {
        let mut account = configured_ledger(c, name)?;
        let due: Vec<_> = account
            .pending_cash
            .iter()
            .filter(|p| p.available_at_ms <= at)
            .cloned()
            .collect();
        if due.is_empty() {
            continue;
        }
        for pending in &due {
            account.cash = add(account.cash, pending.amount)?;
            audit(
                c,
                "paper_cash_settled",
                name,
                &json!({"at_ms":at,"cash":pending}),
            )?;
        }
        account.pending_cash.retain(|p| p.available_at_ms > at);
        save_ledger(c, name, &account)?;
    }
    Ok(())
}
pub(super) fn corporate_action(
    c: &Connection,
    config: &PaperConfig,
    clock: &Clock,
    event: &PaperEventKind,
) -> Result<()> {
    let (id, symbol, pay_at) = match event {
        PaperEventKind::Dividend {
            action_id,
            symbol,
            pay_at_ms,
            ..
        }
        | PaperEventKind::Split {
            action_id,
            symbol,
            pay_at_ms,
            ..
        } => (action_id, symbol, *pay_at_ms),
        _ => return Err(invalid("Expected corporate action")),
    };
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        || !symbol_valid(symbol)
        || pay_at < clock.at_ms
        || pay_at > MAX_AT_MS
    {
        return Err(invalid("Invalid corporate action identity/time"));
    }
    let key = format!("paper_action:{id}");
    if meta::exists(c, &key)? {
        return Err(Error::Duplicate(
            "Corporate action already applied; retry the original event sequence".into(),
        ));
    }
    match event {
        PaperEventKind::Dividend { cash_per_share, .. } if !positive_bounded(*cash_per_share) => {
            return Err(invalid("Invalid dividend amount"));
        }
        PaperEventKind::Split {
            numerator,
            denominator,
            cash_in_lieu_price,
            ..
        } if *numerator == 0
            || *denominator == 0
            || *numerator > 10000
            || *denominator > 10000
            || !positive_bounded(*cash_in_lieu_price) =>
        {
            return Err(invalid("Invalid split terms"));
        }
        _ => {}
    }
    if matches!(event, PaperEventKind::Split { .. }) {
        for mut order in open_orders(c)?
            .into_iter()
            .filter(|o| self::symbol(o) == symbol)
        {
            end_order(c, &mut order, PaperOrderStatus::Canceled, clock.at_ms)?;
        }
    }
    for name in config.accounts.keys() {
        let mut account = configured_ledger(c, name)?;
        let Some(position) = account.positions.get_mut(symbol) else {
            continue;
        };
        if position.quantity.is_zero() {
            continue;
        }
        let amount = match event {
            PaperEventKind::Dividend { cash_per_share, .. } => {
                let cash = mul(position.quantity, *cash_per_share)?;
                account.realized_pnl = add(account.realized_pnl, cash)?;
                cash
            }
            PaperEventKind::Split {
                numerator,
                denominator,
                cash_in_lieu_price,
                ..
            } => {
                let exact = div(
                    mul(position.quantity, Decimal::from(*numerator))?,
                    Decimal::from(*denominator),
                )?;
                let fractional = exact.fract();
                let removed_basis = if exact < Decimal::ONE {
                    position.cost_basis
                } else {
                    div(mul(position.cost_basis, fractional)?, exact)?
                        .round_dp(8)
                        .min(position.cost_basis)
                };
                let cash = mul(fractional, *cash_in_lieu_price)?.round_dp(2);
                position.quantity = exact.trunc();
                position.cost_basis = sub(position.cost_basis, removed_basis)?;
                account.realized_pnl = add(account.realized_pnl, sub(cash, removed_basis)?)?;
                cash
            }
            _ => unreachable!(),
        };
        credit_cash(&mut account, amount, pay_at, clock.at_ms, id.clone())?;
        save_ledger(c, name, &account)?;
    }
    c.execute("DELETE FROM paper_quotes WHERE symbol=?1", [symbol])
        .map_err(sql)?;
    put(c, &key, &clock.sequence)?;
    audit(
        c,
        "paper_corporate_action",
        id,
        &serde_json::to_value(event)?,
    )
}

impl PaperBroker {
    /// Verify ledger, order and reservation identities in a consistent snapshot.
    /// This detects inconsistencies, not coordinated hostile rewrites.
    pub async fn verify_integrity(&self) -> Result<PaperIntegrityReport> {
        let config = self.config.clone();
        self.journal
            .database()
            .run(move |connection| {
                let tx = connection.transaction().map_err(sql)?;
                let sqlite: String = tx
                    .query_row("PRAGMA integrity_check", [], |row| row.get(0))
                    .map_err(sql)?;
                if sqlite != "ok" {
                    return Err(Error::Storage("SQLite integrity check failed".into()));
                }
                let clock: Clock = get(&tx, "paper_clock")?;
                let (events, latest): (i64, i64) = tx
                    .query_row(
                        "SELECT COUNT(*), COALESCE(MAX(sequence), 0) FROM paper_events",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .map_err(sql)?;
                if u64::try_from(events).ok() != Some(clock.sequence)
                    || u64::try_from(latest).ok() != Some(clock.sequence)
                {
                    return Err(Error::Storage("Event continuity invariant failed".into()));
                }
                let open = open_orders(&tx)?;
                for (name, settings) in &config.accounts {
                    let account = configured_ledger(&tx, name)?;
                    let basis =
                        account
                            .positions
                            .values()
                            .try_fold(Decimal::ZERO, |sum, position| {
                                if position.quantity < Decimal::ZERO
                                    || !position.quantity.fract().is_zero()
                                    || position.cost_basis < Decimal::ZERO
                                    || (position.quantity.is_zero()
                                        && !position.cost_basis.is_zero())
                                {
                                    return Err(Error::Storage("Position invariant failed".into()));
                                }
                                add(sum, position.cost_basis)
                            })?;
                    let pending =
                        account
                            .pending_cash
                            .iter()
                            .try_fold(Decimal::ZERO, |sum, credit| {
                                if credit.amount < Decimal::ZERO {
                                    return Err(Error::Storage(
                                        "Cash credit invariant failed".into(),
                                    ));
                                }
                                add(sum, credit.amount)
                            })?;
                    if account.cash < Decimal::ZERO
                        || account.fees < Decimal::ZERO
                        || add(add(account.cash, pending)?, basis)?
                            != add(settings.initial_cash, account.realized_pnl)?
                    {
                        return Err(Error::Storage(
                            "Ledger conservation invariant failed".into(),
                        ));
                    }
                    let mut held = Decimal::ZERO;
                    let mut sells: BTreeMap<String, Decimal> = BTreeMap::new();
                    for order in open.iter().filter(|order| &order.account == name) {
                        held = add(held, order.reserved_cash)?;
                        if !buy(order) {
                            let value = sells.entry(symbol(order).into()).or_default();
                            *value = add(*value, order.remaining_quantity)?;
                        }
                    }
                    if held > account.cash
                        || sells.iter().any(|(symbol, quantity)| {
                            *quantity
                                > account
                                    .positions
                                    .get(symbol)
                                    .map_or(Decimal::ZERO, |position| position.quantity)
                        })
                    {
                        return Err(Error::Storage(
                            "Cash/inventory reservation invariant failed".into(),
                        ));
                    }
                }
                let mut count = 0;
                let mut statement = tx
                    .prepare("SELECT payload FROM paper_orders ORDER BY id")
                    .map_err(sql)?;
                let rows = statement
                    .query_map([], |row| row.get::<_, String>(0))
                    .map_err(sql)?;
                for row in rows {
                    let order: PaperOrder = serde_json::from_str(&row.map_err(sql)?)?;
                    validate_order(&order.request)?;
                    if order.filled_quantity < Decimal::ZERO
                        || order.remaining_quantity < Decimal::ZERO
                        || add(order.filled_quantity, order.remaining_quantity)?
                            != order.request.order_leg_collection[0].quantity
                        || order.reserved_cash != reserve_cash(&order, &config)?
                    {
                        return Err(Error::Storage(
                            "Order quantity/reservation invariant failed".into(),
                        ));
                    }
                    let tagged: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM used_order_tags WHERE account=?1 AND tag=?2)",
                    params![order.account, order.request.tag], |row| row.get(0),
                ).map_err(sql)?;
                    let (quantity, notional, state): (String, String, String) = tx
                        .query_row(
                            "SELECT quantity, notional, state FROM reservations WHERE id=?1",
                            [format!("paper-{}", order.order_id)],
                            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                        )
                        .map_err(sql)?;
                    if !tagged
                        || quantity.parse::<Decimal>().ok() != Some(order.remaining_quantity)
                        || notional.parse::<Decimal>().ok() != Some(order.reserved_cash)
                        || (state == "held") != order.status.is_open()
                    {
                        return Err(Error::Storage(
                            "Durable order reservation/tag mismatch".into(),
                        ));
                    }
                    count += 1;
                }
                Ok(PaperIntegrityReport {
                    model_version: MODEL_VERSION.into(),
                    accounts: config.accounts.len(),
                    orders: count,
                    event_sequence: clock.sequence,
                })
            })
            .await
    }
}

pub(super) fn payload_receipt(payload: &str) -> String {
    let hash = ring::digest::digest(&ring::digest::SHA256, payload.as_bytes());
    let hex = hash
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("sha256:{hex}")
}

impl PaperBroker {
    /// Back up state before replacing event payloads with SHA-256 receipts.
    /// Results and audit history remain available for exact retry semantics.
    /// This does not delete receipts or provide immutable external retention.
    pub async fn archive_events(
        &self,
        destination: PathBuf,
        through_sequence: u64,
    ) -> Result<PaperArchiveReport> {
        if through_sequence == 0 || through_sequence > i64::MAX as u64 {
            return Err(invalid("Invalid archive sequence"));
        }
        self.journal.database().backup(destination.clone()).await?;
        self.journal
            .database()
            .write(move |connection| {
                use std::io::Read;
                let archive = rusqlite::Connection::open_with_flags(
                    &destination,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                )
                .map_err(sql)?;
                let saved: Clock = get(&archive, "paper_clock")?;
                if through_sequence > saved.sequence {
                    return Err(invalid("Archive does not cover requested frontier"));
                }
                let mut file = std::fs::File::open(&destination)?;
                let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
                let mut buffer = [0_u8; 65536];
                loop {
                    let bytes = file.read(&mut buffer)?;
                    if bytes == 0 {
                        break;
                    }
                    digest.update(&buffer[..bytes]);
                }
                let hash = digest
                    .finish()
                    .as_ref()
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>();
                let tx = connection
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(sql)?;
                let mut cursor = 0_i64;
                let mut compacted = 0;
                loop {
                    let batch = {
                        let mut statement = tx.prepare(SELECT_EVENT_PAGE).map_err(sql)?;
                        statement
                            .query_map(params![cursor, through_sequence as i64], |row| {
                                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                            })
                            .map_err(sql)?
                            .collect::<std::result::Result<Vec<_>, _>>()
                            .map_err(sql)?
                    };
                    if batch.is_empty() {
                        break;
                    }
                    for (sequence, payload) in batch {
                        cursor = sequence;
                        if payload.starts_with("sha256:") {
                            continue;
                        }
                        let saved: String = archive
                            .query_row(SELECT_EVENT_PAYLOAD, [sequence], |row| row.get(0))
                            .map_err(sql)?;
                        if payload != saved {
                            return Err(Error::Storage("Archived event payload mismatch".into()));
                        }
                        tx.execute(
                            REPLACE_EVENT_PAYLOAD,
                            params![sequence, payload_receipt(&payload)],
                        )
                        .map_err(sql)?;
                        compacted += 1;
                    }
                }
                let report = PaperArchiveReport {
                    through_sequence,
                    compacted,
                    archive_path: destination,
                    sha256: hash,
                };
                put(&tx, &format!("paper_archive:{through_sequence}"), &report)?;
                audit(
                    &tx,
                    "paper_events_archived",
                    &through_sequence.to_string(),
                    &serde_json::to_value(&report)?,
                )?;
                tx.commit().map_err(sql)?;
                Ok(report)
            })
            .await
    }
}

impl PaperBroker {
    /// Number of atomically captured mutations. Missing on historical runs that
    /// predate capture; never infer complete history from partial audit records.
    pub async fn captured_command_count(&self) -> Result<u64> {
        self.journal
            .database()
            .run(|connection| {
                meta::get_json(connection, "paper_capture_count")?
                    .ok_or_else(|| Error::Storage("Run lacks complete command capture".into()))
            })
            .await
    }
}
