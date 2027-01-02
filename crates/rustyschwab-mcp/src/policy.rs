//! Re-exports the transport-agnostic authorization policy from
//! `rustyschwab-control` alongside the MCP handler that enforces it.

pub use crate::authorized::{AuthorizedServer, HOLD_ENDED_EVENT};
pub use rustyschwab_control::policy::*;

#[cfg(test)]
pub(crate) mod tests {
    use super::PrincipalPolicy;
    use serde_json::Value;

    pub(crate) fn policy() -> PrincipalPolicy {
        serde_json::from_value(serde_json::json!({"name":"desk","token_sha256":"a".repeat(64),"tools":["get_account","get_accounts","check_order","place_order","cancel_order","stream_snapshot"],"accounts":["A"],"max_quantity":"2","max_notional":"100","require_approval":true})).unwrap()
    }

    pub(crate) fn order(quantity: Value) -> Value {
        serde_json::json!({"orderStrategyType":"SINGLE","orderType":"LIMIT","session":"NORMAL","duration":"DAY","price":"50","orderLegCollection":[{"quantity":quantity,"instruction":"BUY","instrument":{"symbol":"AAPL","assetType":"EQUITY"}}]})
    }
}
