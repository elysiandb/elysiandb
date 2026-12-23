use elysiandb::gocompat::json;

use crate::delete_requests::start;

#[test]
fn a_query_with_an_escaped_star_keeps_only_the_ids_that_hold_a_star() {
    let s = start();
    for id in ["a*b", "aXb", "A*B"] {
        s.must(200, "POST", "/api/book", &format!(r#"{{"id":"{id}"}}"#));
    }

    let got = s.must(
        200,
        "POST",
        "/api/query",
        r#"{"entity":"book","filters":{"id":{"eq":"a\\*b"}}}"#,
    );

    let value = json::unmarshal_value(&got.body).expect("JSON");
    let mut ids: Vec<&str> = value
        .as_array()
        .expect("array")
        .iter()
        .filter_map(|item| item.as_object()?.get("id")?.as_str())
        .collect();
    ids.sort();
    assert_eq!(ids, ["A*B", "a*b"]);
}
