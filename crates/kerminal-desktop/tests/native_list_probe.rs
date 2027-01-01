//! RPC fixture boundary tests without opening desktop windows.
//!
//! @author kongweiguang

#[path = "acceptance/native_list_probe/protocol.rs"]
mod protocol;

use serde_json::{Value, json};

/// Requests pin the view identity, avoiding tests using the wrong protocol path.
fn request(start: usize, end: usize) -> Value {
    json!({"jsonrpc":"2.0", "id":7, "method":"view.fetch", "params": {
        "view":"native-probe", "instance":"native-probe-instance", "node":"rows", "range":[start,end]
    }})
}

/// The last page still uses a half-open range and cannot exceed 100k rows or pre-generate all data.
#[test]
fn fetches_only_the_requested_final_range() {
    let response = protocol::handle(&request(99_998, 100_000)).unwrap();
    assert_eq!(response["id"], 7);
    assert_eq!(response["result"]["range"], json!([99_998, 100_000]));
    assert_eq!(response["result"]["rows"].as_array().unwrap().len(), 2);
    assert_eq!(response["result"]["rows"][1]["index"], 99_999);
}

/// Empty, over-wide, out-of-range, and wrong target identity must not produce success receipts.
#[test]
fn rejects_out_of_bounds_and_wrong_view() {
    assert!(protocol::handle(&request(2, 2)).is_err());
    assert!(protocol::handle(&request(0, 513)).is_err());
    assert!(protocol::handle(&request(99_999, 100_001)).is_err());
    let mut wrong = request(0, 2);
    wrong["params"]["node"] = json!("other");
    assert!(protocol::handle(&wrong).is_err());
}
