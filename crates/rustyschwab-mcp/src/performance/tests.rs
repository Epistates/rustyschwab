use super::*;

fn d(v: &str) -> Decimal {
    v.parse().unwrap()
}

fn orders(value: Value) -> Vec<Order> {
    serde_json::from_value(value).unwrap()
}

fn all() -> SymbolFilter {
    SymbolFilter::new(None)
}

fn execution(legs: Value) -> Value {
    json!({"activityType": "EXECUTION", "executionType": "FILL", "executionLegs": legs})
}

#[test]
fn executions_become_fills_mapped_to_their_legs_in_time_order() {
    let found = extract(
        &orders(json!([
            {"orderId": 12, "enteredTime": "2026-01-05T15:00:00+0000",
             "orderLegCollection": [
                {"legId": 1, "instruction": "SELL_TO_CLOSE", "quantity": 4,
                 "instrument": {"assetType": "EQUITY", "symbol": "ABC"}}],
             "orderActivityCollection": [execution(json!([
                {"legId": 1, "quantity": 4, "price": 12.5, "fee": 0.04,
                 "time": "2026-01-05T15:00:01+0000"}]))]},
            {"orderId": 11, "enteredTime": "2026-01-05T14:00:00+0000",
             "orderLegCollection": [
                {"legId": 1, "instruction": "BUY", "quantity": 4,
                 "instrument": {"assetType": "EQUITY", "symbol": "ABC"}}],
             "orderActivityCollection": [
                execution(json!([{"legId": 1, "quantity": 1, "price": 10.01,
                                  "time": "2026-01-05T14:00:05+0000"}])),
                execution(json!([{"legId": 1, "quantity": 3, "price": 10.02,
                                  "time": "2026-01-05T14:00:09+0000"}]))]},
        ])),
        &Multipliers::new(),
        &all(),
    );
    assert_eq!(found.orders_with_fills, 2);
    assert_eq!(found.skipped, 0);
    let summary: Vec<_> = found
        .fills
        .iter()
        .map(|f| (f.side, f.quantity, f.price, f.order_id.as_deref()))
        .collect();
    assert_eq!(
        summary,
        [
            (Side::Buy, d("1"), d("10.01"), Some("11")),
            (Side::Buy, d("3"), d("10.02"), Some("11")),
            (Side::Sell, d("4"), d("12.5"), Some("12")),
        ]
    );
    assert!(found.fills.iter().all(|f| f.multiplier == Decimal::ONE));
    // Schwab sends no fee; the paper venue's rides on the execution leg.
    let fees: Vec<_> = found.fills.iter().map(|f| f.fee).collect();
    assert_eq!(fees, [d("0"), d("0"), d("0.04")]);
    assert!(found.fills[0].at_ms < found.fills[1].at_ms);
}

#[test]
fn a_fill_of_every_leg_of_a_spread_and_of_nested_children_is_found_once() {
    let spread = json!({
        "orderId": 20, "orderStrategyType": "TRIGGER",
        "orderLegCollection": [
            {"legId": 1, "instruction": "BUY_TO_OPEN", "quantity": 2,
             "instrument": {"assetType": "OPTION", "symbol": "ABC  260116C00100000",
                            "underlyingSymbol": "ABC"}},
            {"legId": 2, "instruction": "SELL_TO_OPEN", "quantity": 2,
             "instrument": {"assetType": "OPTION", "symbol": "ABC  260116C00110000",
                            "underlyingSymbol": "ABC"}}],
        "orderActivityCollection": [execution(json!([
            {"legId": 2, "quantity": 2, "price": 1.0, "time": "2026-01-05T14:00:00+0000"},
            {"legId": 1, "quantity": 2, "price": 3.5, "time": "2026-01-05T14:00:00+0000"}]))],
        "childOrderStrategies": [
            {"orderId": 21,
             "orderLegCollection": [
                {"legId": 1, "instruction": "SELL_TO_CLOSE", "quantity": 2,
                 "instrument": {"assetType": "OPTION", "symbol": "ABC  260116C00100000"}}],
             "orderActivityCollection": [execution(json!([
                {"legId": 1, "quantity": 2, "price": 4.0,
                 "time": "2026-01-06T14:00:00+0000"}]))]}]
    });
    // The same child also listed on its own must not be counted twice.
    let listed = orders(json!([spread, {"orderId": 21}]));
    let found = extract(&listed, &Multipliers::new(), &all());
    assert_eq!(found.fills.len(), 3);
    assert_eq!(found.orders_with_fills, 2);
    // Options carry the standard multiplier by default.
    assert!(found.fills.iter().all(|f| f.multiplier == d("100")));
    // The spread's two fills share a time and stay in the order Schwab
    // listed them, each on the leg its id names.
    assert_eq!(found.fills[0].symbol, "ABC  260116C00110000");
    assert_eq!(found.fills[0].side, Side::Sell);
    assert_eq!(found.fills[1].symbol, "ABC  260116C00100000");
    assert_eq!(found.fills[1].side, Side::Buy);
    assert_eq!(found.fills[2].side, Side::Sell);

    // A verified multiplier wins over Schwab's, which wins over 100.
    let verified = Multipliers::from([("ABC  260116C00100000".to_owned(), d("10"))]);
    let found = extract(&listed, &verified, &all());
    assert_eq!(found.fills[0].multiplier, d("100"));
    assert_eq!(found.fills[1].multiplier, d("10"));
    let adjusted = orders(json!([{
        "orderId": 30,
        "orderLegCollection": [{"legId": 1, "instruction": "BUY_TO_OPEN", "quantity": 1,
            "instrument": {"assetType": "OPTION", "symbol": "XYZ1 260116C00050000",
                           "optionMultiplier": 150}}],
        "orderActivityCollection": [execution(json!([
            {"legId": 1, "quantity": 1, "price": 2.0, "time": "2026-01-05T14:00:00+0000"}]))]
    }]));
    let found = extract(&adjusted, &Multipliers::new(), &all());
    assert_eq!(found.fills[0].multiplier, d("150"));
}

#[test]
fn a_missing_leg_id_falls_back_to_the_only_or_the_numbered_leg() {
    let one = json!({"instruction": "BUY", "quantity": 1,
                         "instrument": {"assetType": "EQUITY", "symbol": "ONE"}});
    let found = extract(
        &orders(json!([
            {"orderId": 1, "orderLegCollection": [one],
             "orderActivityCollection": [execution(json!([
                {"quantity": 1, "price": 5.0, "time": "2026-01-05T14:00:00+0000"}]))]},
            {"orderId": 2,
             "orderLegCollection": [
                {"instruction": "BUY", "quantity": 1,
                 "instrument": {"assetType": "EQUITY", "symbol": "A"}},
                {"instruction": "SELL", "quantity": 1,
                 "instrument": {"assetType": "EQUITY", "symbol": "B"}}],
             "orderActivityCollection": [execution(json!([
                {"legId": 2, "quantity": 1, "price": 6.0,
                 "time": "2026-01-05T14:00:01+0000"},
                // No id on a two-leg order says nothing about which leg.
                {"quantity": 1, "price": 7.0, "time": "2026-01-05T14:00:02+0000"}]))]},
        ])),
        &Multipliers::new(),
        &all(),
    );
    let symbols: Vec<_> = found.fills.iter().map(|f| f.symbol.as_str()).collect();
    assert_eq!(symbols, ["ONE", "B"]);
    assert_eq!(found.skipped, 1);
}

#[test]
fn only_filled_executions_with_usable_numbers_count() {
    let leg = json!([{"legId": 1, "instruction": "BUY", "quantity": 5,
                          "instrument": {"assetType": "EQUITY", "symbol": "ABC"}}]);
    let at = "2026-01-05T14:00:00+0000";
    let found = extract(
        &orders(json!([{
            "orderId": 1, "enteredTime": at, "orderLegCollection": leg,
            "orderActivityCollection": [
                {"activityType": "ORDER_ACTION", "executionType": "FILL",
                 "executionLegs": [{"legId": 1, "quantity": 5, "price": 9.0, "time": at}]},
                execution(json!([{"legId": 1, "quantity": 5, "price": 0.0, "time": at}])),
                {"activityType": "EXECUTION", "executionType": "CANCELED",
                 "executionLegs": [{"legId": 1, "quantity": 5, "price": 9.0, "time": at}]},
                execution(json!([{"legId": 1, "price": 9.0, "time": at}])),
                // No `executionType` is a fill, as `get_order_status` reads it.
                {"activityType": "EXECUTION",
                 "executionLegs": [{"legId": 1, "quantity": 2, "price": 9.5, "time": at}]},
                // No time of its own: the order's entry time stands in.
                execution(json!([{"legId": 1, "quantity": 3, "price": 9.25}])),
            ]
        }])),
        &Multipliers::new(),
        &all(),
    );
    let fills: Vec<_> = found.fills.iter().map(|f| (f.quantity, f.price)).collect();
    assert_eq!(fills, [(d("2"), d("9.5")), (d("3"), d("9.25"))]);
    // The zero price and the missing quantity; the other two never counted.
    assert_eq!(found.skipped, 2);
}

#[test]
fn unvalued_assets_unknown_instructions_and_other_symbols_are_set_aside() {
    let book = orders(json!([
        {"orderId": 1,
         "orderLegCollection": [
            {"legId": 1, "instruction": "BUY", "quantity": 1,
             "instrument": {"assetType": "FUTURE", "symbol": "/ES"}}],
         "orderActivityCollection": [execution(json!([
            {"legId": 1, "quantity": 1, "price": 5000.0, "time": "2026-01-05T14:00:00+0000"}]))]},
        {"orderId": 2,
         "orderLegCollection": [
            {"legId": 1, "instruction": "EXCHANGE", "quantity": 1,
             "instrument": {"assetType": "EQUITY", "symbol": "ABC"}}],
         "orderActivityCollection": [execution(json!([
            {"legId": 1, "quantity": 1, "price": 5.0, "time": "2026-01-05T14:00:00+0000"}]))]},
        {"orderId": 3,
         "orderLegCollection": [
            {"legId": 1, "instruction": "BUY", "quantity": 1,
             "instrument": {"assetType": "OPTION", "symbol": "ABC  260116C00100000",
                            "underlyingSymbol": "ABC"}},
            {"legId": 2, "instruction": "BUY", "quantity": 1,
             "instrument": {"assetType": "EQUITY", "symbol": "XYZ"}}],
         "orderActivityCollection": [execution(json!([
            {"legId": 1, "quantity": 1, "price": 2.0, "time": "2026-01-05T14:00:00+0000"},
            {"legId": 2, "quantity": 1, "price": 8.0, "time": "2026-01-05T14:00:00+0000"}]))]},
    ]));
    let found = extract(&book, &Multipliers::new(), &all());
    assert_eq!(found.skipped, 2);
    assert_eq!(found.fills.len(), 2);

    // A symbol filter matches an option by its underlying, ignoring case.
    let found = extract(
        &book,
        &Multipliers::new(),
        &SymbolFilter::new(Some(&["abc ".into()])),
    );
    let symbols: Vec<_> = found.fills.iter().map(|f| f.symbol.as_str()).collect();
    assert_eq!(symbols, ["ABC  260116C00100000"]);
    let found = extract(
        &book,
        &Multipliers::new(),
        &SymbolFilter::new(Some(&["XYZ".into()])),
    );
    assert_eq!(found.fills.len(), 1);
    assert!(SymbolFilter::new(Some(&[])).0.is_none());
}

#[test]
fn the_window_defaults_to_thirty_days_and_stays_inside_schwabs_horizon() {
    let at = |text: &str| text.parse::<Timestamp>().unwrap();
    let now = at("2026-03-01T12:00:00Z");
    let request = |extra: Value| {
        let mut args = json!({"account_hash": "A"});
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        Request::parse(args).unwrap()
    };

    let bare = Window::resolve(&request(json!({})), now, true).unwrap();
    assert_eq!(bare.until, now);
    assert_eq!(bare.since, at("2026-01-30T12:00:00Z"));
    assert!(!bare.clamped);

    let long = request(json!({"since": "2025-06-01"}));
    let clamped = Window::resolve(&long, now, true).unwrap();
    assert_eq!(
        clamped.since,
        now - SignedDuration::from_hours(ORDER_LOOKBACK_DAYS * 24)
    );
    assert!(clamped.clamped);
    // The paper venue has no such horizon.
    let paper = Window::resolve(&long, now, false).unwrap();
    assert_eq!(paper.since, at("2025-06-01T00:00:00Z"));
    assert!(!paper.clamped);

    let ending = request(json!({"until": "2026-02-10"}));
    let w = Window::resolve(&ending, now, true).unwrap();
    assert_eq!(w.until, at("2026-02-10T23:59:59.999Z"));
    assert_eq!(
        w.since,
        w.until - SignedDuration::from_hours(DEFAULT_WINDOW_DAYS * 24)
    );

    let inverted = request(json!({"since": "2026-02-10", "until": "2026-02-01"}));
    assert!(Window::resolve(&inverted, now, true).is_err());
    let ancient = request(json!({"since": "2025-01-01", "until": "2025-02-01"}));
    let refused = Window::resolve(&ancient, now, true).unwrap_err();
    assert!(refused.message.contains("until"), "{}", refused.message);
    assert!(Request::parse(json!({"since": "2026-02-10"})).is_err());
}

#[test]
fn keys_are_camel_cased_except_instrument_symbols() {
    let cased = camel_case(json!({
        "net_pnl": 1,
        "symbols": {"BRK_B": {"open_quantity": 2, "trades": {"win_rate": 0.5}}},
        "round_trips": [{"entry_at_ms": 1}],
    }));
    assert_eq!(
        cased,
        json!({
            "netPnl": 1,
            "symbols": {"BRK_B": {"openQuantity": 2, "trades": {"winRate": 0.5}}},
            "roundTrips": [{"entryAtMs": 1}],
        })
    );
}

#[test]
fn a_report_lists_the_latest_round_trips_and_nulls_what_needs_equity() {
    let at = |i: i64| 1_767_625_200_000 + i * 60_000;
    let mut fills = Vec::new();
    for i in 0..(MAX_ROUND_TRIPS as i64 + 5) {
        for (side, price, offset) in [(Side::Buy, "10", 0), (Side::Sell, "11", 1)] {
            fills.push(Fill {
                symbol: "ABC".into(),
                side,
                quantity: Decimal::ONE,
                price: d(price),
                fee: Decimal::ZERO,
                at_ms: at(i * 2 + offset),
                multiplier: Decimal::ONE,
                order_id: None,
                event_sequence: None,
            });
        }
    }
    let report = analyze(&fills, &BTreeMap::new(), d("1000")).unwrap();
    let known = payload(&report, true).unwrap();
    assert_eq!(known["roundTripsTotal"], 105);
    assert_eq!(known["roundTripsOmitted"], 5);
    let listed = known["roundTrips"].as_array().unwrap();
    assert_eq!(listed.len(), MAX_ROUND_TRIPS);
    assert_eq!(listed[0]["entryAtMs"], at(10));
    assert_eq!(known["realizedPnl"], "105");
    assert_eq!(known["trades"]["winRate"], 1.0);
    assert_eq!(known["startEquity"], "1000");
    assert!(known.get("daily").is_none() && known.get("excessReturn").is_none());
    assert_eq!(known["symbols"]["ABC"]["openQuantity"], "0");

    let unknown = payload(&report, false).unwrap();
    for field in [
        "startEquity",
        "netReturn",
        "maxDrawdown",
        "sharpe",
        "calmar",
    ] {
        assert_eq!(unknown[field], Value::Null, "{field}");
    }
    assert_eq!(unknown["realizedPnl"], "105");
}

#[test]
fn holdings_the_fills_do_not_explain_are_reported() {
    let fill = |side, quantity: &str| Fill {
        symbol: "ABC".into(),
        side,
        quantity: d(quantity),
        price: d("10"),
        fee: Decimal::ZERO,
        at_ms: 1_767_625_200_000,
        multiplier: Decimal::ONE,
        order_id: None,
        event_sequence: None,
    };
    let report = analyze(&[fill(Side::Buy, "5")], &BTreeMap::new(), d("100")).unwrap();
    assert!(reconcile(&report, &BTreeMap::from([("ABC".to_owned(), 5.0)])).is_empty());
    let off = reconcile(&report, &BTreeMap::from([("ABC".to_owned(), 8.0)]));
    assert_eq!(off.len(), 1);
    assert!(off[0].starts_with("ABC: the account holds 8"), "{off:?}");
    assert_eq!(reconcile(&report, &BTreeMap::new()).len(), 1);

    let positions: Vec<Position> = serde_json::from_value(json!([
        {"longQuantity": 5.0, "instrument": {"assetType": "EQUITY", "symbol": "ABC"}},
        {"shortQuantity": 2.0, "instrument": {"assetType": "EQUITY", "symbol": "XYZ"}},
    ]))
    .unwrap();
    assert_eq!(
        held(&positions),
        BTreeMap::from([("ABC".to_owned(), 5.0), ("XYZ".to_owned(), -2.0)])
    );
}

#[test]
fn a_quote_marks_by_mark_then_midpoint_then_last_and_a_stale_one_not_at_all() {
    let item = |value: Value| serde_json::from_value::<QuoteItem>(value).unwrap();
    assert_eq!(
        mark_of(&item(
            json!({"quote": {"mark": 12.5, "bidPrice": 1.0, "askPrice": 3.0}})
        )),
        Some(d("12.5"))
    );
    assert_eq!(
        mark_of(&item(
            json!({"quote": {"bidPrice": 10.0, "askPrice": 10.02, "lastPrice": 9.0}})
        )),
        Some(d("10.01"))
    );
    assert_eq!(
        mark_of(&item(
            json!({"quote": {"bidPrice": 0.0, "askPrice": 10.0, "lastPrice": 9.0}})
        )),
        Some(d("9"))
    );
    assert_eq!(mark_of(&item(json!({"quote": {"mark": 0.0}}))), None);
    assert_eq!(
        mark_of(&item(json!({"fresh": false, "quote": {"mark": 12.5}}))),
        None
    );
}

#[test]
fn volume_checked_arithmetic_marks_overflow_unpriced_instead_of_panicking() {
    let mut vol = Volume::default();
    vol.add(Decimal::MAX, Some(Decimal::from(2)), Decimal::from(2));
    assert!(vol.unpriced);
    let mut other = Volume::default();
    other.add(Decimal::ONE, Some(Decimal::from(10)), Decimal::ONE);
    // Overflowed notional falls back to quantity share without panicking.
    assert!(other.share_of(&vol).is_some());
}
