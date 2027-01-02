//! Broker responses are decoded as typed values, after the integral-float
//! normalization the SDK applies: neither may panic on any input.
#![no_main]
use libfuzzer_sys::fuzz_target;
use rustyschwab_types::{accounts::Account, market_data, trading};

fuzz_target!(|data: &[u8]| {
    let Some((&selector, payload)) = data.split_first() else {
        return;
    };
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(payload) else {
        return;
    };
    rustyschwab_types::common::normalize_integral_numbers(&mut value);
    match selector % 10 {
        0 => {
            let _ = serde_json::from_value::<Vec<trading::Order>>(value);
        }
        1 => {
            let _ = serde_json::from_value::<Vec<Account>>(value);
        }
        2 => {
            let _ = serde_json::from_value::<market_data::QuotesResponse>(value);
        }
        3 => {
            let _ = serde_json::from_value::<market_data::OptionChainResponse>(value);
        }
        4 => {
            let _ = serde_json::from_value::<market_data::PriceHistoryResponse>(value);
        }
        5 => {
            let _ = serde_json::from_value::<market_data::MoversResponse>(value);
        }
        6 => {
            let _ = serde_json::from_value::<market_data::MarketsHoursResponse>(value);
        }
        7 => {
            let _ = serde_json::from_value::<market_data::Instrument>(value);
        }
        8 => {
            let _ = serde_json::from_value::<trading::Transaction>(value);
        }
        _ => {
            let _ = serde_json::from_value::<trading::OrderPreview>(value);
        }
    }
});
