//! Account types including balances, positions, and user preferences.
//!
//! This module contains types for account-related API responses:
//!
//! - Account details and balances
//! - Position information
//! - User preferences and streamer info
//!
//! Response types keep fields this crate does not model in `extra` (Schwab
//! adds them, for example `aggregatedBalance`), except
//! [`StreamerInfo`],
//! whose unmodelled fields could be credentials.

use crate::common::AccountsInstrument;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

type Extra = HashMap<String, serde_json::Value>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct AccountNumberHash {
    pub account_number: String,
    pub hash_value: String,
}

impl AccountNumberHash {
    /// An account number and the hash Schwab's account paths take in its place.
    pub fn new(account_number: impl Into<String>, hash_value: impl Into<String>) -> Self {
        Self {
            account_number: account_number.into(),
            hash_value: hash_value.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Account {
    pub securities_account: SecuritiesAccount,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct SecuritiesAccount {
    pub account_number: String,
    #[serde(rename = "type")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub round_trips: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_day_trader: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_closing_only_restricted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub positions: Option<Vec<Position>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initial_balances: Option<Balance>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_balances: Option<Balance>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub projected_balances: Option<Balance>,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Position {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_quantity: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub average_price: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_day_cost: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_day_profit_loss: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_day_profit_loss_percentage: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub long_quantity: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settled_long_quantity: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settled_short_quantity: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instrument: Option<AccountsInstrument>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market_value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maintenance_requirement: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub average_long_price: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub average_short_price: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tax_lot_average_long_price: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tax_lot_average_short_price: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub long_open_profit_loss: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_open_profit_loss: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_session_long_quantity: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_session_short_quantity: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_cost: Option<f64>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// One of an account's three balance blocks. Margin and cash accounts
/// report different fields, and the initial, current and projected blocks
/// each carry a subset, so everything is optional: a cash account's
/// spending power is `cash_available_for_trading`, a margin account's is
/// `buying_power` and `available_funds`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Balance {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accrued_interest: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cash_balance: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cash_receipts: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub long_option_market_value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub liquidation_value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub long_market_value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub money_market_fund: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub savings: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_market_value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_deposits: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_funds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_funds_non_marginable_trade: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub buying_power: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub buying_power_non_marginable_trade: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub day_trading_buying_power: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub day_trading_buying_power_call: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub equity: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub equity_percentage: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub long_margin_value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maintenance_call: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maintenance_requirement: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub margin: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub margin_equity: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reg_t_call: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_balance: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_margin_value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_option_market_value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sma: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mutual_fund_value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bond_value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub margin_balance: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub long_stock_value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_stock_value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub day_trading_equity_call: Option<f64>,
    /// Projected block of a margin account.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stock_buying_power: Option<f64>,
    /// Projected block: the account is in a margin or cash call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_in_call: Option<bool>,
    /// Cash accounts (and a margin account's initial block).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cash_available_for_trading: Option<f64>,
    /// Cash accounts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cash_available_for_withdrawal: Option<f64>,
    /// Cash accounts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cash_call: Option<f64>,
    /// Cash accounts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cash_debit_call_value: Option<f64>,
    /// Cash accounts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub long_non_marginable_market_value: Option<f64>,
    /// Cash accounts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_cash: Option<f64>,
    /// Cash accounts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unsettled_cash: Option<f64>,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct AccountsResponse {
    pub accounts: Vec<Account>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct UserPreferences {
    pub accounts: Option<Vec<AccountPreferences>>,
    pub streamer_info: Option<Vec<StreamerInfo>>,
    pub offers: Option<Vec<Offer>>,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct AccountPreferences {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_number: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary_account: Option<bool>,
    #[serde(rename = "type")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nick_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_color: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_acct_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_position_effect: Option<bool>,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct StreamerInfo {
    #[serde(default, deserialize_with = "crate::common::null_or_default")]
    pub streamer_socket_url: String,
    #[serde(default, deserialize_with = "crate::common::null_or_default")]
    pub schwab_client_customer_id: String,
    #[serde(default, deserialize_with = "crate::common::null_or_default")]
    pub schwab_client_correl_id: String,
    #[serde(default, deserialize_with = "crate::common::null_or_default")]
    pub schwab_client_channel: String,
    #[serde(default, deserialize_with = "crate::common::null_or_default")]
    pub schwab_client_function_id: String,
}

impl std::fmt::Debug for StreamerInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamerInfo")
            .field("streamer_socket_url", &self.streamer_socket_url)
            .field("schwab_client_customer_id", &"[REDACTED]")
            .field("schwab_client_correl_id", &"[REDACTED]")
            .field("schwab_client_channel", &self.schwab_client_channel)
            .field("schwab_client_function_id", &self.schwab_client_function_id)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Offer {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level2_permissions: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mkt_data_permission: Option<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streamer_info_redacts_ids_in_debug_and_defaults_missing_or_null_fields() {
        let info: StreamerInfo = serde_json::from_str(
            r#"{
                "streamerSocketUrl": "wss://streamer.example/ws",
                "schwabClientCustomerId": "secret-cust-123",
                "schwabClientCorrelId": "secret-correl-456",
                "schwabClientChannel": "N9",
                "schwabClientFunctionId": "APIAPP"
            }"#,
        )
        .unwrap();
        let dbg = format!("{info:?}");
        assert!(!dbg.contains("secret-cust-123"), "{dbg}");
        assert!(!dbg.contains("secret-correl-456"), "{dbg}");
        assert!(dbg.contains("[REDACTED]"), "{dbg}");
        assert!(dbg.contains("wss://streamer.example/ws"), "{dbg}");
        assert!(dbg.contains("N9"), "{dbg}");

        let empty: StreamerInfo = serde_json::from_str("{}").unwrap();
        assert_eq!(empty.streamer_socket_url, "");
        assert_eq!(empty.schwab_client_customer_id, "");
        let nulled: StreamerInfo = serde_json::from_str(
            r#"{"streamerSocketUrl":null,"schwabClientCustomerId":null,"schwabClientCorrelId":null,"schwabClientChannel":null,"schwabClientFunctionId":null}"#,
        )
        .unwrap();
        assert_eq!(nulled, empty);
    }
}
