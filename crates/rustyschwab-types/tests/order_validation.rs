//! `OrderRequest::validate` refuses orders Schwab would reject or misread,
//! before anything is sent.

use rustyschwab_types::jiff::civil::date;
use rustyschwab_types::trading::{
    OptionSymbol, OrderDuration, OrderInstruction, OrderRequest, OrderRequestLeg, OrderSession,
    OrderType, PriceLinkBasis, PriceLinkType,
};
use rustyschwab_types::{Decimal, ValidationErrorKind};
use serde_json::json;

fn d(s: &str) -> Decimal {
    s.parse().unwrap()
}

fn buy(n: u32) -> OrderRequestLeg {
    OrderRequestLeg::equity(OrderInstruction::Buy, "AAPL", n)
}

fn parse(value: serde_json::Value) -> Result<OrderRequest, String> {
    serde_json::from_value::<OrderRequest>(value).map_err(|e| e.to_string())
}

fn rejects(order: &OrderRequest, needle: &str) {
    let err = order.validate().expect_err("order should be rejected");
    assert!(
        err.to_string().contains(needle),
        "{err:?} does not mention {needle:?}"
    );
}

#[test]
fn bracket_exits_must_straddle_a_priced_entry() {
    let entry = OrderRequest::limit(buy(10), d("150"));
    // Both exits above a long entry: the stop would fire at once.
    assert!(entry.clone().bracket(d("170"), d("160")).is_err());
    // Both below: the take-profit is marketable at once.
    assert!(entry.clone().bracket(d("140"), d("130")).is_err());
    entry.clone().bracket(d("160"), d("140")).unwrap();
    // Shorts mirror it.
    let short = OrderRequest::limit(
        OrderRequestLeg::equity(OrderInstruction::SellShort, "AAPL", 10),
        d("150"),
    );
    assert!(short.clone().bracket(d("155"), d("160")).is_err());
    short.bracket(d("140"), d("160")).unwrap();
    // A market entry has no price to compare.
    OrderRequest::market(buy(10))
        .bracket(d("170"), d("160"))
        .unwrap();
}

#[test]
fn top_level_quantity_must_match_the_legs() {
    let mut order = OrderRequest::limit(buy(10), d("150"));
    order.quantity = Some(d("999"));
    rejects(&order, "quantity must equal");
    order.quantity = Some(d("10"));
    order.validate().unwrap();

    // A complex order's quantity is its unit count: a 1x2x1 butterfly of 5
    // has legs of 5, 10 and 5, each a whole multiple of it.
    let leg = |instruction, strike: &str, n: u32| {
        OrderRequestLeg::option(instruction, format!("XYZ   240315C00{strike}000"), n)
    };
    let mut fly = OrderRequest::net_debit(
        vec![
            leg(OrderInstruction::BuyToOpen, "045", 5),
            leg(OrderInstruction::SellToOpen, "050", 10),
            leg(OrderInstruction::BuyToOpen, "055", 5),
        ],
        d("0.50"),
    );
    fly.quantity = Some(d("5"));
    fly.validate().unwrap();
    fly.quantity = Some(d("3"));
    rejects(&fly, "whole multiple");
}

#[test]
fn each_order_type_takes_exactly_its_fields() {
    let mut market = OrderRequest::market(buy(1));
    market.price = Some(d("1"));
    rejects(&market, "does not take price");

    let mut limit = OrderRequest::limit(buy(1), d("1"));
    limit.stop_price = Some(d("1"));
    rejects(&limit, "does not take stopPrice");

    let mut limit = OrderRequest::limit(buy(1), d("1"));
    limit.stop_price_offset = Some(d("1"));
    limit.stop_price_link_basis = Some(PriceLinkBasis::Bid);
    limit.stop_price_link_type = Some(PriceLinkType::Value);
    rejects(&limit, "does not take stopPriceOffset");

    let mut stop = OrderRequest::stop(buy(1), d("1"));
    stop.price = Some(d("1"));
    rejects(&stop, "does not take price");

    for kind in [
        OrderType::Cabinet,
        OrderType::Exercise,
        OrderType::NonMarketable,
    ] {
        let mut order = OrderRequest::market(buy(1));
        order.order_type = Some(kind);
        rejects(&order, "cannot be submitted");
    }

    let single_leg_debit = OrderRequest::net_debit(
        vec![OrderRequestLeg::option(
            OrderInstruction::BuyToOpen,
            "XYZ   240315P00045000",
            1,
        )],
        d("0.10"),
    );
    rejects(&single_leg_debit, "two or more legs");
}

#[test]
fn trailing_stops_trail_a_real_basis_by_a_sane_amount() {
    let trailing = |basis, link, offset: &str| {
        OrderRequest::trailing_stop(
            OrderRequestLeg::equity(OrderInstruction::Sell, "AAPL", 1),
            basis,
            link,
            d(offset),
        )
    };
    trailing(PriceLinkBasis::Bid, PriceLinkType::Percent, "5")
        .validate()
        .unwrap();
    rejects(
        &trailing(PriceLinkBasis::Bid, PriceLinkType::Percent, "150"),
        "below 100",
    );
    rejects(
        &trailing(PriceLinkBasis::Manual, PriceLinkType::Value, "1"),
        "MANUAL",
    );
    // A value offset is a price and must respect the tick.
    let value = trailing(PriceLinkBasis::Bid, PriceLinkType::Value, "0.005");
    value.validate().unwrap();
    assert!(value.validate_price_increment(d("0.01")).is_err());
}

#[test]
fn sessions_and_durations_fit_the_order_type() {
    rejects(
        &OrderRequest::market(buy(1)).with_session(OrderSession::Pm),
        "only LIMIT",
    );
    OrderRequest::limit(buy(1), d("1"))
        .with_session(OrderSession::Pm)
        .validate()
        .unwrap();
    let mut moc = OrderRequest::market(buy(1));
    moc.order_type = Some(OrderType::MarketOnClose);
    moc.validate().unwrap();
    rejects(&moc.with_duration(OrderDuration::Gtc), "DAY duration");
}

/// Schwab answers 400 to an equity order with any duration but DAY,
/// GOOD_TILL_CANCEL or FILL_OR_KILL; an option order is not judged.
#[test]
fn equity_orders_take_the_durations_schwab_accepts() {
    let equity = OrderRequest::limit(buy(1), d("150"));
    for duration in [
        OrderDuration::Day,
        OrderDuration::Gtc,
        OrderDuration::FillOrKill,
    ] {
        equity.clone().with_duration(duration).validate().unwrap();
    }
    for duration in [
        OrderDuration::ImmediateOrCancel,
        OrderDuration::EndOfWeek,
        OrderDuration::EndOfMonth,
        OrderDuration::NextEndOfMonth,
    ] {
        let err = equity
            .clone()
            .with_duration(duration)
            .validate()
            .unwrap_err();
        assert_eq!(err.kind(), ValidationErrorKind::Structure);
        assert_eq!(err.field(), Some("duration"));
    }
    OrderRequest::limit(
        OrderRequestLeg::option(OrderInstruction::BuyToOpen, "AAPL  240517P00190000", 1),
        d("1.50"),
    )
    .with_duration(OrderDuration::ImmediateOrCancel)
    .validate()
    .unwrap();
}

/// An ETF leg, as positions report one (`COLLECTIVE_INVESTMENT`), is a
/// valid order: whether to take it is the risk provider's call. The
/// built-in provider refuses it; a deployment's own provider may not.
#[test]
fn an_etf_leg_is_left_to_the_risk_provider() {
    let mut etf = OrderRequestLeg::equity(OrderInstruction::Buy, "SPY", 1);
    etf.instrument.asset_type = rustyschwab_types::common::AssetType::CollectiveInvestment;
    OrderRequest::limit(etf, d("500")).validate().unwrap();
}

#[test]
fn instructions_symbols_and_quantities_fit_the_asset() {
    let equity_with_option_instruction = OrderRequest::market(OrderRequestLeg::equity(
        OrderInstruction::BuyToOpen,
        "AAPL",
        1,
    ));
    let wrong = equity_with_option_instruction.validate().unwrap_err();
    assert_eq!(wrong.kind(), ValidationErrorKind::NotAllowed);
    assert_eq!(wrong.field(), Some("orderLegCollection[0].instruction"));

    let option_with_equity_instruction = OrderRequest::market(OrderRequestLeg::option(
        OrderInstruction::Buy,
        "AAPL  240517P00190000",
        1,
    ));
    let wrong = option_with_equity_instruction.validate().unwrap_err();
    assert_eq!(wrong.field(), Some("orderLegCollection[0].instruction"));
    assert!(wrong.to_string().contains("BUY_TO_OPEN"), "{wrong}");

    // Asset types this SDK does not submit are refused, not sent unchecked.
    let mut index = OrderRequestLeg::equity(OrderInstruction::Buy, "$SPX", 1);
    index.instrument.asset_type = rustyschwab_types::common::AssetType::Index;
    let refused = OrderRequest::market(index).validate().unwrap_err();
    assert_eq!(refused.kind(), ValidationErrorKind::Unsupported);
    assert_eq!(
        refused.field(),
        Some("orderLegCollection[0].instrument.assetType")
    );

    let not_osi = OrderRequest::market(OrderRequestLeg::option(
        OrderInstruction::BuyToOpen,
        "AAPL",
        1,
    ));
    rejects(&not_osi, "OSI");

    let fractional_contracts = OrderRequest::market(OrderRequestLeg::option(
        OrderInstruction::BuyToOpen,
        "AAPL  240517P00190000",
        d("1.5"),
    ));
    rejects(&fractional_contracts, "whole contracts");
    rejects(
        &OrderRequest::market(OrderRequestLeg::equity(
            OrderInstruction::Buy,
            "AAPL",
            d("0.001"),
        )),
        "whole shares",
    );
    for symbol in [" aapl ", "aapl", "AAPL "] {
        rejects(
            &OrderRequest::market(OrderRequestLeg::equity(OrderInstruction::Buy, symbol, 1)),
            "upper case",
        );
    }
}

#[test]
fn oco_parents_carry_nothing_executable() {
    let mut oco = OrderRequest::one_cancels_other(
        OrderRequest::limit(buy(1), d("1")),
        OrderRequest::limit(buy(1), d("2")),
    );
    oco.validate().unwrap();
    oco.session = Some(OrderSession::Normal);
    rejects(&oco, "no executable parent");
    oco.session = None;
    oco.stop_price_offset = Some(d("1"));
    rejects(&oco, "no executable parent");
}

#[test]
fn strategies_nest_at_most_eight_levels() {
    let leaf = || OrderRequest::limit(buy(1), d("1"));
    let nest = |levels: usize| {
        let mut order = leaf();
        for _ in 1..levels {
            order = leaf().triggers(order);
        }
        order
    };
    nest(8).validate().unwrap();
    rejects(&nest(9), "at most 8 levels");
}

#[test]
fn unknown_enum_values_decode_but_are_never_sent() {
    let order = parse(json!({
        "orderType": "ICEBERG", "session": "NORMAL", "duration": "DAY",
        "price": "1", "orderStrategyType": "SINGLE",
        "orderLegCollection": [{"instruction": "BUY", "quantity": "1",
            "instrument": {"symbol": "AAPL", "assetType": "EQUITY"}}]
    }))
    .unwrap();
    assert_eq!(order.order_type, Some(OrderType::Unknown));
    rejects(&order, "orderType is not a value Schwab accepts");

    let leg = parse(json!({
        "orderType": "MARKET", "session": "NORMAL", "duration": "DAY",
        "orderStrategyType": "SINGLE",
        "orderLegCollection": [{"instruction": "BUY", "quantity": "1",
            "instrument": {"symbol": "AAPL", "assetType": "CRYPTO"}}]
    }))
    .unwrap();
    rejects(&leg, "assetType");
}

#[test]
fn request_decimals_parse_exactly_or_not_at_all() {
    let order = |price: serde_json::Value| {
        parse(json!({
            "orderType": "LIMIT", "session": "NORMAL", "duration": "DAY",
            "price": price, "orderStrategyType": "SINGLE",
            "orderLegCollection": [{"instruction": "BUY", "quantity": "1",
                "instrument": {"symbol": "AAPL", "assetType": "EQUITY"}}]
        }))
    };
    assert_eq!(order(json!("150.25")).unwrap().price, Some(d("150.25")));
    assert_eq!(order(json!(150)).unwrap().price, Some(d("150")));
    for bad in [
        json!("1_000"),
        json!(" 1"),
        json!("1e3"),
        json!("1.00000000000000000000000000001"),
        json!(""),
    ] {
        assert!(order(bad.clone()).is_err(), "{bad} should be rejected");
    }
}

/// Schwab's order examples always send `quantity` as a JSON number, and
/// prices as strings or numbers: quantities go out as numbers, exactly.
#[test]
fn quantities_are_sent_as_exact_json_numbers() {
    let mut order = OrderRequest::limit(buy(10), d("150.25"));
    order.quantity = Some(d("10"));
    let wire = serde_json::to_value(&order).unwrap();
    assert_eq!(wire["quantity"], json!(10));
    assert_eq!(wire["orderLegCollection"][0]["quantity"], json!(10));
    assert_eq!(wire["price"], json!("150.25"));
    // Fund dollar amounts are fractional; they survive the float spelling.
    let mut fund = buy(1);
    fund.quantity = d("1000.05");
    assert_eq!(
        serde_json::to_value(&fund).unwrap()["quantity"].to_string(),
        "1000.05"
    );
    // More digits than a float carries is refused, never rounded.
    fund.quantity = d("0.1234567890123456789");
    assert!(serde_json::to_value(&fund).is_err());
    // Either spelling reads back to the same order.
    assert_eq!(parse(wire).unwrap(), order);
}

#[test]
fn osi_symbols_parse_only_their_canonical_form() {
    // 2070 is 2070, not 1970.
    let late: OptionSymbol = "AAPL  700117C00100000".parse().unwrap();
    assert_eq!(late.expiration(), date(2070, 1, 17));
    for padded in ["  AAPL240517P00190000", "aapl  240517P00190000"] {
        assert!(padded.parse::<OptionSymbol>().is_err(), "{padded}");
    }
}

fn option_leg(instruction: &str, symbol: &str, quantity: u32) -> serde_json::Value {
    json!({"quantity": quantity, "instruction": instruction,
        "instrument": {"symbol": symbol, "assetType": "OPTION"}})
}

/// Rules over the legs together: what Schwab answers 400 for, refused with
/// the field that is wrong.
#[test]
fn legs_are_judged_together() {
    let call = |strike: &str| format!("AAPL  301218C00{strike}000");
    let spread = |order_type: &str, legs: Vec<serde_json::Value>, strategy: &str| {
        parse(json!({
            "orderStrategyType": "SINGLE", "orderType": order_type, "session": "NORMAL",
            "duration": "DAY", "price": "1.00", "complexOrderStrategyType": strategy,
            "orderLegCollection": legs
        }))
        .unwrap()
    };
    let vertical = vec![
        option_leg("BUY_TO_OPEN", &call("150"), 1),
        option_leg("SELL_TO_OPEN", &call("160"), 1),
    ];
    spread("NET_DEBIT", vertical.clone(), "VERTICAL")
        .validate()
        .unwrap();
    // Several legs are priced as one.
    rejects(
        &spread("LIMIT", vertical.clone(), "VERTICAL"),
        "priced together",
    );
    // A named strategy has its number of legs, on one underlying.
    let mut three = vertical.clone();
    three.push(option_leg("SELL_TO_OPEN", &call("170"), 1));
    rejects(&spread("NET_DEBIT", three, "VERTICAL"), "takes 2 legs");
    let mixed = vec![
        option_leg("BUY_TO_OPEN", &call("150"), 1),
        option_leg("SELL_TO_OPEN", "MSFT  301218C00400000", 1),
    ];
    rejects(&spread("NET_DEBIT", mixed, "VERTICAL"), "one underlying");
    // No leg repeats another.
    let repeated = vec![
        option_leg("BUY_TO_OPEN", &call("150"), 1),
        option_leg("BUY_TO_OPEN", &call("150"), 1),
    ];
    let err = spread("NET_DEBIT", repeated, "CUSTOM")
        .validate()
        .unwrap_err();
    assert_eq!(err.field(), Some("orderLegCollection[1]"));
    // Options trade only in the regular session.
    let single_option = parse(json!({
        "orderStrategyType": "SINGLE", "orderType": "LIMIT", "session": "AM",
        "duration": "DAY", "price": "1.00",
        "orderLegCollection": [option_leg("BUY_TO_OPEN", &call("150"), 1)]
    }))
    .unwrap();
    rejects(&single_option, "NORMAL session");
}

/// An order for nothing is refused before it is sent: a single order for
/// no shares, a strategy with a leg of no contracts, and a strategy for no
/// units, each naming the quantity at fault.
#[test]
fn an_order_for_nothing_is_refused() {
    let no_shares = OrderRequest::limit(buy(0), d("150"))
        .validate()
        .unwrap_err();
    assert_eq!(no_shares.kind(), ValidationErrorKind::OutOfRange);
    assert_eq!(no_shares.field(), Some("orderLegCollection[0].quantity"));

    let call = |strike: &str| format!("AAPL  301218C00{strike}000");
    let vertical = |contracts: u32| {
        parse(json!({
            "orderStrategyType": "SINGLE", "orderType": "NET_DEBIT", "session": "NORMAL",
            "duration": "DAY", "price": "1.00",
            "orderLegCollection": [
                option_leg("BUY_TO_OPEN", &call("150"), contracts),
                option_leg("SELL_TO_OPEN", &call("160"), contracts)]
        }))
        .unwrap()
    };
    vertical(1).validate().unwrap();
    let no_contracts = vertical(0).validate().unwrap_err();
    assert_eq!(no_contracts.kind(), ValidationErrorKind::OutOfRange);
    assert_eq!(no_contracts.field(), Some("orderLegCollection[0].quantity"));
    let mut no_units = vertical(1);
    no_units.quantity = Some(Decimal::ZERO);
    let no_units = no_units.validate().unwrap_err();
    assert_eq!(no_units.kind(), ValidationErrorKind::OutOfRange);
    assert_eq!(no_units.field(), Some("quantity"));
}

/// A trailing offset in ticks is a whole number of ticks.
#[test]
fn a_tick_offset_is_whole() {
    let order = parse(json!({
        "orderStrategyType": "SINGLE", "orderType": "TRAILING_STOP", "session": "NORMAL",
        "duration": "DAY", "stopPriceLinkBasis": "LAST", "stopPriceLinkType": "TICK",
        "stopPriceOffset": "2.5",
        "orderLegCollection": [{"quantity": 1, "instruction": "SELL",
            "instrument": {"symbol": "AAPL", "assetType": "EQUITY"}}]
    }))
    .unwrap();
    let err = order.validate().unwrap_err();
    assert_eq!(err.kind(), ValidationErrorKind::NotWhole);
    assert_eq!(err.field(), Some("stopPriceOffset"));
}

/// A stop entry's trigger is the price a bracket's exits must straddle.
#[test]
fn a_stop_entry_bracket_straddles_its_trigger() {
    let entry = OrderRequest::stop(buy(1), d("155"));
    assert!(entry.clone().bracket(d("160"), d("158")).is_err());
    entry.bracket(d("160"), d("150")).unwrap();
}

/// A reported order becomes the request that would place it again, to
/// edit for a replacement: Schwab's bookkeeping and the tag are left out.
#[test]
fn a_reported_order_becomes_its_request() {
    let order: rustyschwab_types::trading::Order = serde_json::from_value(json!({
        "orderId": 77, "status": "WORKING", "tag": "rs-original",
        "session": "NORMAL", "duration": "DAY", "orderType": "LIMIT",
        "orderStrategyType": "SINGLE", "price": 150.25, "quantity": 10.0,
        "filledQuantity": 0.0, "remainingQuantity": 10.0,
        "releaseTime": "2030-01-02T14:30:00+0000",
        "orderLegCollection": [{"orderLegType": "EQUITY", "legId": 1,
            "instruction": "BUY", "quantity": 10.0,
            "instrument": {"assetType": "EQUITY", "symbol": "AAPL"}}]
    }))
    .unwrap();
    let mut request = OrderRequest::try_from(&order).unwrap();
    assert_eq!(request.price, Some(d("150.25")));
    assert_eq!(request.order_leg_collection[0].quantity, d("10"));
    assert!(request.tag.is_none());
    assert!(request.release_time.is_some());
    request.validate().unwrap();
    request.price = Some(d("149.50"));
    let wire = serde_json::to_value(&request).unwrap();
    assert_eq!(wire["price"], "149.50");
    assert_eq!(wire["releaseTime"], "2030-01-02T14:30:00.000Z");
}

/// A tag and a symbol are shown to a person approving the order, and a tag
/// is stored in the journal: neither may carry control characters (an escape
/// sequence can repaint a terminal), and a tag is bounded.
#[test]
fn tags_and_symbols_refuse_control_characters_and_tags_are_bounded() {
    let order = || OrderRequest::limit(buy(1), d("10"));
    order().with_tag("rs-ok_1").validate().unwrap();
    order().with_tag("x".repeat(128)).validate().unwrap();
    for bad in ["a\nb", "a\r", "\x1b[2Ka", "a\u{7}", "\0"] {
        rejects(&order().with_tag(bad), "tag");
    }
    rejects(&order().with_tag("x".repeat(129)), "tag");

    let spoofed = OrderRequest::limit(
        OrderRequestLeg::equity(OrderInstruction::Buy, "AA\x1b[2KPL", 1),
        d("10"),
    );
    rejects(&spoofed, "control characters");
}

#[test]
fn wave2b_order_conversion_validation_and_defaults() {
    use rustyschwab_types::common::{AccountsInstrument, AssetType};
    use rustyschwab_types::trading::{
        Order, OrderLeg, OrderLegType, TransactionInstrument, TransactionUser, TransactionsParams,
    };

    // Missing broker enum fields default to Unknown instead of Equity/Buy.
    let acct_inst: AccountsInstrument = serde_json::from_value(json!({})).unwrap();
    assert_eq!(acct_inst.asset_type, AssetType::Unknown);
    let leg: OrderLeg = serde_json::from_value(json!({})).unwrap();
    assert_eq!(leg.order_leg_type, OrderLegType::Unknown);
    assert_eq!(leg.instruction, OrderInstruction::Unknown);
    let tx_inst: TransactionInstrument = serde_json::from_value(json!({})).unwrap();
    assert_eq!(tx_inst.asset_type, AssetType::Unknown);

    // TransactionUser captures unknown fields in extra.
    let user: TransactionUser =
        serde_json::from_value(json!({"login": "jdoe", "newField": 42})).unwrap();
    assert_eq!(user.extra["newField"], 42);

    // Empty CSV deserializes to vec![].
    let params: TransactionsParams = serde_json::from_value(json!({
        "startDate": "2026-01-01T00:00:00Z",
        "endDate": "2026-01-02T00:00:00Z",
        "types": ""
    }))
    .unwrap();
    assert!(params.types.is_empty());

    // TryFrom<&Order> preserves cancelTime, toSymbol, divCapGains and rejects bad inputs.
    let order: Order = serde_json::from_value(json!({
        "session": "NORMAL", "duration": "DAY", "orderType": "MARKET",
        "orderStrategyType": "SINGLE",
        "releaseTime": "2030-01-02T14:30:00+0000",
        "cancelTime": "2030-01-02T16:00:00+0000",
        "orderLegCollection": [{
            "orderLegType": "MUTUAL_FUND", "instruction": "EXCHANGE", "quantity": 10.5,
            "divCapGains": "REINVEST", "toSymbol": "VFIAX",
            "instrument": {"assetType": "MUTUAL_FUND", "symbol": "VTSAX"}
        }]
    }))
    .unwrap();
    let req = OrderRequest::try_from(&order).unwrap();
    assert!(req.cancel_time.is_some());
    assert_eq!(
        req.order_leg_collection[0].to_symbol.as_deref(),
        Some("VFIAX")
    );
    req.validate().unwrap();

    // OrderRequest accepts Schwab +0000 timestamps directly on deserialize.
    let round_trip: OrderRequest = serde_json::from_value(json!({
        "session": "NORMAL", "duration": "DAY", "orderType": "MARKET",
        "orderStrategyType": "SINGLE",
        "releaseTime": "2030-01-02T14:30:00+0000",
        "cancelTime": "2030-01-02T16:00:00+0000",
        "orderLegCollection": [{
            "instruction": "BUY", "quantity": 1,
            "instrument": {"assetType": "EQUITY", "symbol": "AAPL"}
        }]
    }))
    .unwrap();
    assert!(round_trip.release_time.is_some());
    assert!(round_trip.cancel_time.is_some());

    // Unparseable releaseTime/cancelTime and missing orderStrategyType return Err.
    let bad_release: Order = serde_json::from_value(json!({
        "orderStrategyType": "SINGLE", "releaseTime": "not-a-time"
    }))
    .unwrap();
    assert_eq!(
        OrderRequest::try_from(&bad_release).unwrap_err().field(),
        Some("releaseTime")
    );
    let bad_cancel: Order = serde_json::from_value(json!({
        "orderStrategyType": "SINGLE", "cancelTime": "not-a-time"
    }))
    .unwrap();
    assert_eq!(
        OrderRequest::try_from(&bad_cancel).unwrap_err().field(),
        Some("cancelTime")
    );
    let no_strat: Order = serde_json::from_value(json!({})).unwrap();
    assert_eq!(
        OrderRequest::try_from(&no_strat).unwrap_err().field(),
        Some("orderStrategyType")
    );

    // Mutual fund restricted to NORMAL/DAY/MARKET and toSymbol validated.
    let mut bad_mf = req.clone();
    bad_mf.duration = Some(rustyschwab_types::trading::OrderDuration::Gtc);
    assert_eq!(bad_mf.validate().unwrap_err().field(), Some("duration"));
    let mut same_sym = req.clone();
    same_sym.order_leg_collection[0].to_symbol = Some("VTSAX".into());
    assert_eq!(
        same_sym.validate().unwrap_err().field(),
        Some("orderLegCollection[0].toSymbol")
    );

    // activationPrice is checked against tick size.
    let mut conditional = OrderRequest::limit(buy(1), d("10.00"));
    conditional.activation_price = Some(d("10.005"));
    assert_eq!(
        conditional
            .validate_price_increment(d("0.01"))
            .unwrap_err()
            .field(),
        Some("activationPrice")
    );

    // Multi-leg order.quantity must equal gcd of legs and be whole for non-mutual-fund.
    let mut spread: OrderRequest = serde_json::from_value(json!({
        "orderStrategyType": "SINGLE", "orderType": "NET_DEBIT",
        "session": "NORMAL", "duration": "DAY", "price": "1.00", "quantity": 1,
        "orderLegCollection": [
            {"instruction": "BUY_TO_OPEN", "quantity": 2,
             "instrument": {"symbol": "AAPL  301218C00150000", "assetType": "OPTION"}},
            {"instruction": "SELL_TO_OPEN", "quantity": 4,
             "instrument": {"symbol": "AAPL  301218C00160000", "assetType": "OPTION"}}
        ]
    }))
    .unwrap();
    assert_eq!(spread.validate().unwrap_err().field(), Some("quantity"));
    spread.quantity = Some(d("2"));
    spread.validate().unwrap();
}

#[test]
fn tags_symbols_position_effects_and_leg_sets_enforce_strict_safety() {
    use rustyschwab_types::trading::{ComplexOrderStrategyType, PositionEffect};

    let order = || OrderRequest::limit(buy(1), d("10"));
    for blank in ["", " ", "   ", "\t"] {
        let err = order().with_tag(blank).validate().unwrap_err();
        assert_eq!(err.kind(), ValidationErrorKind::Structure);
        assert_eq!(err.field(), Some("tag"));
    }
    for bidi in [
        '\u{00AD}', '\u{061C}', '\u{200B}', '\u{200F}', '\u{202A}', '\u{202E}', '\u{2060}',
        '\u{2066}', '\u{2069}', '\u{206F}', '\u{FEFF}',
    ] {
        let tag = format!("ok{bidi}tag");
        let err = order().with_tag(tag).validate().unwrap_err();
        assert_eq!(err.field(), Some("tag"), "U+{:04X}", bidi as u32);
        let sym = format!("AA{bidi}PL");
        let err = OrderRequest::limit(
            OrderRequestLeg::equity(OrderInstruction::Buy, sym, 1),
            d("10"),
        )
        .validate()
        .unwrap_err();
        assert_eq!(err.kind(), ValidationErrorKind::Symbol);
        assert_eq!(
            err.field(),
            Some("orderLegCollection[0].instrument.symbol"),
            "U+{:04X}",
            bidi as u32
        );
    }

    // Non-option symbol length cap and internal whitespace.
    OrderRequest::limit(
        OrderRequestLeg::equity(OrderInstruction::Buy, "A".repeat(64), 1),
        d("10"),
    )
    .validate()
    .unwrap();
    for bad_sym in ["A".repeat(65), "AA PL".into(), "AA\tPL".into()] {
        let err = OrderRequest::limit(
            OrderRequestLeg::equity(OrderInstruction::Buy, bad_sym, 1),
            d("10"),
        )
        .validate()
        .unwrap_err();
        assert_eq!(err.kind(), ValidationErrorKind::Symbol);
    }

    // Contradictory instruction vs positionEffect.
    for inst in [
        OrderInstruction::BuyToOpen,
        OrderInstruction::SellToOpen,
        OrderInstruction::SellShort,
        OrderInstruction::SellShortExempt,
    ] {
        let leg = match inst {
            OrderInstruction::BuyToOpen | OrderInstruction::SellToOpen => {
                OrderRequestLeg::option(inst, "AAPL  240517P00190000", 1)
            }
            _ => OrderRequestLeg::equity(inst, "AAPL", 1),
        }
        .with_position_effect(PositionEffect::Closing);
        let err = leg.validate().unwrap_err();
        assert_eq!(err.kind(), ValidationErrorKind::Structure, "{inst:?}");
        assert_eq!(err.field(), Some("positionEffect"));
    }
    for inst in [
        OrderInstruction::BuyToClose,
        OrderInstruction::SellToClose,
        OrderInstruction::BuyToCover,
    ] {
        let leg = match inst {
            OrderInstruction::BuyToClose | OrderInstruction::SellToClose => {
                OrderRequestLeg::option(inst, "AAPL  240517P00190000", 1)
            }
            _ => OrderRequestLeg::equity(inst, "AAPL", 1),
        }
        .with_position_effect(PositionEffect::Opening);
        let err = leg.validate().unwrap_err();
        assert_eq!(err.kind(), ValidationErrorKind::Structure, "{inst:?}");
        assert_eq!(err.field(), Some("positionEffect"));
    }

    // Opposing instructions on the exact same symbol within one order.
    let opposing_eq = OrderRequest::market(buy(1));
    let mut opposing_eq = opposing_eq;
    opposing_eq
        .order_leg_collection
        .push(OrderRequestLeg::equity(OrderInstruction::Sell, "AAPL", 1));
    let err = opposing_eq.validate().unwrap_err();
    assert_eq!(err.kind(), ValidationErrorKind::Structure);
    assert_eq!(err.field(), Some("orderLegCollection[1]"));

    let opposing_opt = OrderRequest::net_debit(
        vec![
            OrderRequestLeg::option(OrderInstruction::BuyToOpen, "AAPL  240517C00150000", 1),
            OrderRequestLeg::option(OrderInstruction::SellToClose, "AAPL  240517C00150000", 1),
        ],
        d("1.00"),
    );
    let err = opposing_opt.validate().unwrap_err();
    assert_eq!(err.kind(), ValidationErrorKind::Structure);
    assert_eq!(err.field(), Some("orderLegCollection[1]"));

    // Pure option complex strategies require OPTION on every leg.
    for strategy in [
        ComplexOrderStrategyType::Vertical,
        ComplexOrderStrategyType::BackRatio,
        ComplexOrderStrategyType::Calendar,
        ComplexOrderStrategyType::Diagonal,
        ComplexOrderStrategyType::Straddle,
        ComplexOrderStrategyType::Strangle,
        ComplexOrderStrategyType::Butterfly,
        ComplexOrderStrategyType::Condor,
        ComplexOrderStrategyType::IronCondor,
        ComplexOrderStrategyType::DoubleDiagonal,
        ComplexOrderStrategyType::UnbalancedButterfly,
        ComplexOrderStrategyType::UnbalancedCondor,
        ComplexOrderStrategyType::UnbalancedIronCondor,
        ComplexOrderStrategyType::UnbalancedVerticalRoll,
    ] {
        let legs = match strategy {
            ComplexOrderStrategyType::Butterfly | ComplexOrderStrategyType::UnbalancedButterfly => {
                vec![
                    OrderRequestLeg::equity(OrderInstruction::Buy, "AAPL", 1),
                    OrderRequestLeg::option(
                        OrderInstruction::SellToOpen,
                        "AAPL  240517C00150000",
                        2,
                    ),
                    OrderRequestLeg::option(
                        OrderInstruction::BuyToOpen,
                        "AAPL  240517C00160000",
                        1,
                    ),
                ]
            }
            ComplexOrderStrategyType::Condor
            | ComplexOrderStrategyType::IronCondor
            | ComplexOrderStrategyType::DoubleDiagonal
            | ComplexOrderStrategyType::UnbalancedCondor
            | ComplexOrderStrategyType::UnbalancedIronCondor
            | ComplexOrderStrategyType::UnbalancedVerticalRoll => vec![
                OrderRequestLeg::equity(OrderInstruction::Buy, "AAPL", 1),
                OrderRequestLeg::option(OrderInstruction::SellToOpen, "AAPL  240517C00150000", 1),
                OrderRequestLeg::option(OrderInstruction::SellToOpen, "AAPL  240517P00140000", 1),
                OrderRequestLeg::option(OrderInstruction::BuyToOpen, "AAPL  240517P00130000", 1),
            ],
            _ => vec![
                OrderRequestLeg::equity(OrderInstruction::Buy, "AAPL", 1),
                OrderRequestLeg::option(OrderInstruction::SellToOpen, "AAPL  240517C00150000", 1),
            ],
        };
        let err = OrderRequest::net_debit(legs, d("1.00"))
            .with_complex_strategy(strategy)
            .validate()
            .unwrap_err();
        assert_eq!(err.kind(), ValidationErrorKind::Structure, "{strategy:?}");
        assert_eq!(
            err.field(),
            Some("orderLegCollection[0].instrument.assetType"),
            "{strategy:?}"
        );
    }

    // Covered still allows an equity leg paired with an option leg.
    OrderRequest::net_credit(
        vec![
            OrderRequestLeg::equity(OrderInstruction::Buy, "AAPL", 100),
            OrderRequestLeg::option(OrderInstruction::SellToOpen, "AAPL  240517C00150000", 1),
        ],
        d("100.00"),
    )
    .with_complex_strategy(ComplexOrderStrategyType::Covered)
    .validate()
    .unwrap();
}
