//! Response redaction for MCP tools.
//!
//! The Schwab SDK returns full account numbers, streaming credentials,
//! and user-identity fields (name, login, broker rep code, etc.) verbatim.
//! An MCP client in LLM-land has no need for any of those, and leaking
//! them gives the LLM material to impersonate the user at the streamer
//! or to exfiltrate identifying info via tool responses.
//!
//! This module walks every tool response and:
//!
//! 1. **Drops** streamer credentials and user-identity fields wholesale
//!    (they're not useful to a remote client and removing them is
//!    safer than truncating them).
//! 2. **Masks** raw account numbers to `***<last-4>` — enough to let
//!    the LLM correlate entries across tool calls without revealing
//!    the full number.
//!
//! Redaction is keyed on JSON field names (Schwab sends camelCase on
//! the wire) rather than on tool identity, so it covers nested and
//! compound responses (positions inside accounts, orders inside
//! account-orders, and so on) without per-tool wiring.
//!
//! ## The kill switch only un-masks account numbers
//!
//! Dropping streamer credentials and identity fields (step 1) is
//! **unconditional** — there is no legitimate reason to ever hand the
//! LLM a login credential or a broker rep code, so no env var can turn
//! that off. Only the account-number *masking* (step 2) is debuggable:
//! `SCHWAB_MCP_REDACT_PII=0` (also `false` / `no` / `off`) reveals full
//! account numbers for local troubleshooting. Defaults to masked.

use serde_json::{Map, Value};

/// JSON field names that are removed entirely from every response.
///
/// Streamer credentials (`schwabClient*`, `streamerSocketUrl`) are
/// used only by the MCP server itself — `ensure_connected` reads them
/// via the internal client path. A remote caller never needs them.
/// Both camelCase (REST `/userPreference`) and PascalCase (streamer
/// response frames, per `docs.md` §2) spellings are listed because
/// Schwab's wire format differs between the two surfaces.
///
/// `TransactionUser` identity fields (`login`, `userId`, `cdDomainId`,
/// `systemUserName`, `firstName`, `lastName`, `brokerRepCode`) are
/// individually identifying and have no trading or reconciliation use.
const DROP_FIELDS: &[&str] = &[
    // camelCase (GET /userPreference response — `StreamerInfo`)
    "schwabClientCustomerId",
    "schwabClientCorrelId",
    "schwabClientChannel",
    "schwabClientFunctionId",
    "streamerSocketUrl",
    // PascalCase (streamer request echo / response frames)
    "SchwabClientCustomerId",
    "SchwabClientCorrelId",
    "SchwabClientChannel",
    "SchwabClientFunctionId",
    // TransactionUser identity
    "cdDomainId",
    "login",
    "userId",
    "systemUserName",
    "firstName",
    "lastName",
    "brokerRepCode",
    // OAuth tokens
    "access_token",
    "refresh_token",
    "id_token",
];

/// Field names whose string value is masked to `***<last-4>`.
///
/// Every account-scoped Schwab endpoint also returns an opaque
/// `hashValue` — the thing subsequent API calls actually take as
/// `account_hash` — so masking the raw number here does not break any
/// round-trip the LLM might need.
///
/// `AccountNumber` (PascalCase) appears in the JSON payload embedded in
/// `ACCT_ACTIVITY` streamer frames (`messageData`).
const MASK_ACCOUNT_FIELDS: &[&str] = &[
    "accountNumber",
    "AccountNumber",
    "displayAcctId",
    "DisplayAcctId",
];

/// Free-text fields that can name another account (a transfer's
/// description, a journal's memo, or status/activity messages): 8- to
/// 12-digit runs in them are masked as in error prose (see
/// [`mask_accounts_in_text`]), while longer order/activity IDs stay readable.
const MASK_TEXT_FIELDS: &[&str] = &[
    "description",
    "memo",
    "statusDescription",
    "activityMessage",
    "message",
];

/// Whether account-number masking is on (the `SCHWAB_MCP_REDACT_PII`
/// env var).
///
/// Explicit off values (`0`, `false`, `no`, `off`, case-insensitive)
/// disable *masking only* — credentials and identity fields are dropped
/// regardless (see module docs). Everything else — including unset —
/// keeps masking on.
pub fn account_masking_enabled() -> bool {
    match std::env::var("SCHWAB_MCP_REDACT_PII") {
        Err(_) => true,
        Ok(v) => !matches!(
            v.to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
    }
}

/// Walk `value` in-place: always drop credential/identity fields, and
/// mask account numbers unless masking is disabled via env.
pub fn apply(value: &mut Value) {
    redact_with(value, account_masking_enabled());
}

/// Unconditional full redaction (drop + mask) — a test helper so the
/// env-insensitive behavior can be exercised in parallel without
/// fighting `SCHWAB_MCP_REDACT_PII` racing between test threads.
#[cfg(test)]
pub(crate) fn redact(value: &mut Value) {
    redact_with(value, true);
}

/// Core walk. `mask_accounts` gates *only* the account-number masking;
/// credential/identity dropping always runs.
fn redact_with(value: &mut Value, mask_accounts: bool) {
    match value {
        Value::Object(map) => redact_object(map, mask_accounts),
        Value::Array(items) => {
            for item in items {
                redact_with(item, mask_accounts);
            }
        }
        _ => {}
    }
}

fn redact_object(map: &mut Map<String, Value>, mask_accounts: bool) {
    // Always strip credentials + identity — not gated by any env var.
    for field in DROP_FIELDS {
        map.remove(*field);
    }
    if mask_accounts {
        for field in MASK_ACCOUNT_FIELDS {
            if let Some(Value::String(s)) = map.get_mut(*field) {
                *s = mask_account(s);
            }
        }
        for field in MASK_TEXT_FIELDS {
            if let Some(Value::String(s)) = map.get_mut(*field) {
                *s = mask_digit_runs(s);
            }
        }
    }
    for (_, v) in map.iter_mut() {
        redact_with(v, mask_accounts);
    }
}

/// Redact a single streamer content item, already decoded to field names,
/// before it enters the snapshot cache. Credential dropping is
/// unconditional; account-number masking follows the env var (see module
/// docs).
///
/// The name-keyed walk covers `ACCT_ACTIVITY`'s `accountNumber`; the
/// activity payload in `messageData` is JSON serialized *into a string*,
/// which the walk can't see into, so it is parsed and redacted here and
/// then kept as the parsed object, so the event log never hands a consumer
/// JSON it has to parse again. Plain-text `messageData` (errors) stays a
/// string.
pub fn apply_stream_content(service: &str, value: &mut Value) {
    redact_stream_content_with(service, value, account_masking_enabled());
}

#[cfg(test)]
pub(crate) fn redact_stream_content(service: &str, value: &mut Value) {
    redact_stream_content_with(service, value, true);
}

fn redact_stream_content_with(service: &str, value: &mut Value, mask_accounts: bool) {
    redact_with(value, mask_accounts);
    if service != "ACCT_ACTIVITY" {
        return;
    }
    // JSON objects for order events, NULL or plain text for errors — only
    // rewrite what parses as an object. Always recurse so any embedded
    // credentials are dropped even when account masking is disabled for
    // debugging.
    if let Some(slot) = value.get_mut("messageData")
        && let Value::String(s) = slot
    {
        if let Ok(mut inner @ Value::Object(_)) = serde_json::from_str::<Value>(s) {
            redact_with(&mut inner, mask_accounts);
            *slot = inner;
        } else if mask_accounts {
            *s = mask_digit_runs(s);
        }
    }
}

/// Mask what may be an account number inside free text (Schwab's error
/// prose): a standalone run of 8 to 12 digits or a dashed `1234-5678`
/// account number keeps its last four. Longer runs are order or activity
/// IDs and stay readable; shorter ones are quantities and prices. Only
/// when masking is enabled.
pub fn mask_accounts_in_text(text: &str) -> String {
    if !account_masking_enabled() {
        return text.to_owned();
    }
    mask_digit_runs(text)
}

fn mask_digit_runs(text: &str) -> String {
    // First mask standalone `dddd-dddd` dashed account numbers.
    let bytes = text.as_bytes();
    let mut dashed = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        let is_boundary = |idx: isize| {
            if idx < 0 || idx as usize >= bytes.len() {
                true
            } else {
                let b = bytes[idx as usize];
                !b.is_ascii_alphanumeric() && b != b'-'
            }
        };
        if i + 9 <= bytes.len()
            && is_boundary(i as isize - 1)
            && is_boundary((i + 9) as isize)
            && bytes[i..i + 4].iter().all(u8::is_ascii_digit)
            && bytes[i + 4] == b'-'
            && bytes[i + 5..i + 9].iter().all(u8::is_ascii_digit)
        {
            dashed.push_str("***");
            dashed.push_str(&text[i + 5..i + 9]);
            i += 9;
        } else {
            let ch = text[i..].chars().next().unwrap();
            dashed.push(ch);
            i += ch.len_utf8();
        }
    }

    let mut out = String::with_capacity(dashed.len());
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut String| {
        if (8..=12).contains(&run.len()) {
            out.push_str(&mask_account(run));
        } else {
            out.push_str(run);
        }
        run.clear();
    };
    for c in dashed.chars() {
        if c.is_ascii_digit() {
            run.push(c);
        } else {
            flush(&mut run, &mut out);
            out.push(c);
        }
    }
    flush(&mut run, &mut out);
    out
}

fn mask_account(num: &str) -> String {
    let chars: Vec<char> = num.chars().collect();
    let n = chars.len();
    if n <= 4 {
        "****".to_string()
    } else {
        let last4: String = chars[n - 4..].iter().collect();
        format!("***{last4}")
    }
}

pub(crate) fn maybe_mask_account(num: &str) -> String {
    if account_masking_enabled() {
        mask_account(num)
    } else {
        num.to_owned()
    }
}

pub(crate) fn maybe_mask_text(text: &str) -> String {
    if account_masking_enabled() {
        mask_digit_runs(text)
    } else {
        text.to_owned()
    }
}

#[cfg(test)]
mod tests {
    // Env-driven behavior — `account_masking_enabled()` reading
    // `SCHWAB_MCP_REDACT_PII` — is intentionally NOT tested here.
    // `set_var` is process-global and races unavoidably with parallel
    // tests. The env wiring just chooses the `mask_accounts` bool, so we
    // exercise `redact_with(_, false)` directly for the same coverage
    // without the race.

    use super::*;
    use serde_json::json;

    #[test]
    fn account_numbers_in_prose_are_masked_but_order_ids_are_not() {
        assert_eq!(
            mask_digit_runs("Account 12345678 cannot trade AAPL; order 1004055538123 stands"),
            "Account ***5678 cannot trade AAPL; order 1004055538123 stands"
        );
        assert_eq!(
            mask_digit_runs("Account 1234-5678 and 123456789012 on 2026-12-27"),
            "Account ***5678 and ***9012 on 2026-12-27"
        );
        assert_eq!(mask_digit_runs("qty 100 at 150.25"), "qty 100 at 150.25");
        assert_eq!(mask_digit_runs("123456789"), "***6789");
    }

    #[test]
    fn drops_oauth_token_fields() {
        let mut v = json!({
            "access_token": "a",
            "refresh_token": "r",
            "id_token": "i",
            "kept": 1
        });
        redact_with(&mut v, false);
        assert!(v.get("access_token").is_none());
        assert!(v.get("refresh_token").is_none());
        assert!(v.get("id_token").is_none());
        assert_eq!(v["kept"], 1);
    }

    #[test]
    fn mask_account_keeps_last_four() {
        assert_eq!(mask_account("123456789"), "***6789");
        assert_eq!(mask_account("1234"), "****");
        assert_eq!(mask_account(""), "****");
    }

    #[test]
    fn drops_streamer_credentials() {
        let mut v = json!({
            "streamerInfo": [{
                "streamerSocketUrl": "wss://streamer.schwabapi.com/ws",
                "schwabClientCustomerId": "cust-abc",
                "schwabClientCorrelId": "correl-xyz",
                "schwabClientChannel": "N9",
                "schwabClientFunctionId": "APIAPP"
            }]
        });
        redact(&mut v);
        let info = &v["streamerInfo"][0];
        assert!(info.get("streamerSocketUrl").is_none());
        assert!(info.get("schwabClientCustomerId").is_none());
        assert!(info.get("schwabClientCorrelId").is_none());
        assert!(info.get("schwabClientChannel").is_none());
        assert!(info.get("schwabClientFunctionId").is_none());
    }

    #[test]
    fn drops_transaction_user_identity() {
        let mut v = json!({
            "user": {
                "cdDomainId": "DOM",
                "login": "alice",
                "type": "Retail",
                "userId": 12345,
                "systemUserName": "alice@internal",
                "firstName": "Alice",
                "lastName": "Example",
                "brokerRepCode": "R42"
            }
        });
        redact(&mut v);
        let user = &v["user"];
        assert!(user.get("login").is_none());
        assert!(user.get("userId").is_none());
        assert!(user.get("cdDomainId").is_none());
        assert!(user.get("firstName").is_none());
        assert!(user.get("lastName").is_none());
        assert!(user.get("brokerRepCode").is_none());
        assert!(user.get("systemUserName").is_none());
        // `type` is kept — it's role info, not identity.
        assert_eq!(user["type"], "Retail");
    }

    #[test]
    fn masks_account_numbers_recursively() {
        let mut v = json!([
            {"accountNumber": "987654321", "hashValue": "abc"},
            {"securitiesAccount": {"accountNumber": "123456789"}},
        ]);
        redact(&mut v);
        assert_eq!(v[0]["accountNumber"], "***4321");
        assert_eq!(v[0]["hashValue"], "abc");
        assert_eq!(v[1]["securitiesAccount"]["accountNumber"], "***6789");
    }

    #[test]
    fn masks_display_acct_id_and_free_text_status_and_activity_messages() {
        let mut v = json!({
            "displayAcctId": "123456789",
            "DisplayAcctId": "987654321",
            "statusDescription": "Insufficient funds in account 12345678 for order 1004055538123",
            "activityMessage": "Transfer to 1234-5678 completed",
            "message": "Account 123456789012 rejected; order 1004055538123 remains"
        });
        redact(&mut v);
        assert_eq!(v["displayAcctId"], "***6789");
        assert_eq!(v["DisplayAcctId"], "***4321");
        assert_eq!(
            v["statusDescription"],
            "Insufficient funds in account ***5678 for order 1004055538123"
        );
        assert_eq!(v["activityMessage"], "Transfer to ***5678 completed");
        assert_eq!(
            v["message"],
            "Account ***9012 rejected; order 1004055538123 remains"
        );
    }

    #[test]
    fn credentials_and_identity_dropped_even_with_masking_off() {
        // The kill switch (SCHWAB_MCP_REDACT_PII=0) must never resurrect
        // streamer credentials or identity fields — only account masking.
        let mut v = json!({
            "streamerInfo": [{
                "schwabClientCustomerId": "cust-abc",
                "streamerSocketUrl": "wss://streamer.schwabapi.com/ws"
            }],
            "user": { "login": "alice", "firstName": "Alice" },
            "accountNumber": "987654321"
        });
        redact_with(&mut v, false);
        let info = &v["streamerInfo"][0];
        assert!(info.get("schwabClientCustomerId").is_none());
        assert!(info.get("streamerSocketUrl").is_none());
        assert!(v["user"].get("login").is_none());
        assert!(v["user"].get("firstName").is_none());
        // Masking disabled → account number left intact for debugging.
        assert_eq!(v["accountNumber"], "987654321");
    }

    #[test]
    fn acct_activity_drops_inner_credentials_with_masking_off() {
        let mut v = json!({
            "key": "Account Activity",
            "accountNumber": "987654321",
            "messageData": "{\"AccountNumber\":\"987654321\",\"login\":\"alice\"}"
        });
        redact_stream_content_with("ACCT_ACTIVITY", &mut v, false);
        // Account number not masked (debugging), but identity still dropped.
        assert_eq!(v["accountNumber"], "987654321");
        let inner = &v["messageData"];
        assert!(inner.is_object(), "{inner}");
        assert_eq!(inner["AccountNumber"], "987654321");
        assert!(inner.get("login").is_none());
    }

    #[test]
    fn acct_activity_masks_account_fields_inside_message_data() {
        let mut v = json!({
            "seq": 1,
            "key": "Account Activity",
            "accountNumber": "987654321",
            "messageType": "OrderFillCompleted",
            "messageData": "{\"SchwabOrderID\":\"1003811730601\",\"AccountNumber\":\"987654321\",\
                  \"BaseEvent\":{\"EventType\":\"OrderFillCompletedEvent\"}}"
        });
        redact_stream_content("ACCT_ACTIVITY", &mut v);
        assert_eq!(v["accountNumber"], "***4321");
        assert_eq!(v["messageType"], "OrderFillCompleted");
        // Stored as the parsed object, not re-serialized into a string.
        let inner = &v["messageData"];
        assert_eq!(inner["AccountNumber"], "***4321");
        assert_eq!(inner["SchwabOrderID"], "1003811730601");
        assert_eq!(inner["BaseEvent"]["EventType"], "OrderFillCompletedEvent");
        // Subscription echo key is not an account number — untouched.
        assert_eq!(v["key"], "Account Activity");
    }

    #[test]
    fn acct_activity_leaves_non_object_message_data_alone() {
        for text in ["Subscription rejected: bad key", "NULL", "123", "[1]"] {
            let mut v = json!({
                "key": "Account Activity",
                "accountNumber": "987654321",
                "messageType": "ERROR",
                "messageData": text
            });
            redact_stream_content("ACCT_ACTIVITY", &mut v);
            assert_eq!(v["accountNumber"], "***4321");
            assert_eq!(v["messageData"], text);
        }
        let mut err = json!({
            "key": "Account Activity",
            "accountNumber": "987654321",
            "messageType": "ERROR",
            "messageData": "Account 1234-5678 / 987654321012 rejected"
        });
        redact_stream_content("ACCT_ACTIVITY", &mut err);
        assert_eq!(err["messageData"], "Account ***5678 / ***1012 rejected");
    }

    #[test]
    fn other_services_keep_message_data_verbatim() {
        // Only ACCT_ACTIVITY carries JSON-in-a-string; a quote field that
        // happens to parse as JSON must not be rewritten.
        let mut v = json!({"key": "AAPL", "bidPrice": 228.14, "messageData": "{\"a\":1 }"});
        redact_stream_content("LEVELONE_EQUITIES", &mut v);
        assert_eq!(v["bidPrice"], 228.14);
        assert_eq!(v["messageData"], "{\"a\":1 }");
    }

    /// A transfer's description can name the other account; an order or
    /// activity ID (longer) and a price or quantity (shorter) stay readable.
    #[test]
    fn masks_account_numbers_in_descriptions() {
        let mut v = json!({"transactions": [{
            "description": "ELECTRONIC FUNDING RECEIPT FROM 123456789",
            "orderId": 1004538521,
            "memo": "Journal 87654321 qty 100 at 12.50 order 1004538521123"
        }]});
        redact(&mut v);
        assert_eq!(
            v["transactions"][0]["description"],
            "ELECTRONIC FUNDING RECEIPT FROM ***6789"
        );
        assert_eq!(
            v["transactions"][0]["memo"],
            "Journal ***4321 qty 100 at 12.50 order 1004538521123"
        );
        assert_eq!(v["transactions"][0]["orderId"], 1004538521);
    }

    #[test]
    fn preserves_non_sensitive_fields() {
        let mut v = json!({
            "symbol": "AAPL",
            "lastPrice": 150.0,
            "positions": [{"longQuantity": 100.0}],
        });
        redact(&mut v);
        assert_eq!(v["symbol"], "AAPL");
        assert_eq!(v["lastPrice"], 150.0);
        assert_eq!(v["positions"][0]["longQuantity"], 100.0);
    }
}
