use std::io::Write;

use crate::ariane::KvUnreadable;
use crate::gocompat::url;
use crate::httpd::{RequestCtx, STATUS_INTERNAL_SERVER_ERROR, STATUS_NOT_FOUND};
use crate::metrics;
use crate::stat;
use crate::storage;
use crate::wildcard;

use crate::transport::http::observe;

use super::multi_get::{MultiGetEntry, marshal_entries, stats_enabled};

pub type GetEntry = MultiGetEntry;

fn marshal_entry(entry: &GetEntry) -> Vec<u8> {
    let mut out = Vec::new();
    entry.append_json(&mut out);
    out
}

pub fn get_key_controller(ctx: &mut RequestCtx) {
    ctx.set_content_type("text/plain; charset=utf-8");

    let mut key = ctx.param("key").to_vec();

    if let Ok(dec) = url::path_unescape(&key) {
        key = dec;
    }

    let read = if wildcard::key_contains_wildcard(&key) {
        handle_wildcard_key(key, ctx)
    } else {
        handle_single_key(key, ctx)
    };

    match read {
        Ok(()) => ctx.response.header.set("Content-Type", "application/json"),
        Err(err) => fail_unreadable(ctx, &err),
    }
}

pub(super) fn fail_unreadable(ctx: &mut RequestCtx, err: &KvUnreadable) {
    observe::set_error(ctx, err);
    ctx.set_status_code(STATUS_INTERNAL_SERVER_ERROR);
    ctx.set_body_string("Error processing request");
}

fn handle_single_key(key: Vec<u8>, ctx: &mut RequestCtx) -> Result<(), KvUnreadable> {
    if storage::drop_expired_key(&key) {
        metrics::kv_miss();
        if stats_enabled() {
            stat::stats().increment_misses();
        }

        let json_data = marshal_entry(&GetEntry { key, val: None });
        let _ = ctx.write_all(&json_data);
        ctx.set_status_code(STATUS_NOT_FOUND);

        return Ok(());
    }

    let data = match storage::get_by_key(&key) {
        Ok(data) => data,
        Err(err) => {
            if let Some(unreadable) = err.downcast_ref::<KvUnreadable>() {
                return Err(*unreadable);
            }

            metrics::kv_miss();
            if stats_enabled() {
                stat::stats().increment_misses();
            }

            let json_data = marshal_entry(&GetEntry { key, val: None });
            let _ = ctx.write_all(&json_data);
            ctx.set_status_code(STATUS_NOT_FOUND);

            return Ok(());
        }
    };

    metrics::kv_hit();
    if stats_enabled() {
        stat::stats().increment_hits();
    }

    let json_data = marshal_entry(&GetEntry {
        key,
        val: Some(data),
    });

    let _ = ctx.write_all(&json_data);

    Ok(())
}

fn handle_wildcard_key(key: Vec<u8>, ctx: &mut RequestCtx) -> Result<(), KvUnreadable> {
    let mut results: Vec<MultiGetEntry> = Vec::new();
    let data = storage::get_by_wildcard_key(&key)?;

    if data.is_empty() {
        metrics::kv_miss();
        if stats_enabled() {
            stat::stats().increment_misses();
        }

        results.push(MultiGetEntry { key, val: None });

        let json_data = marshal_entries(&results);
        let _ = ctx.write_all(&json_data);

        return Ok(());
    }

    for (k, v) in data {
        results.push(MultiGetEntry {
            key: k,
            val: Some(v),
        });

        metrics::kv_hit();
        if stats_enabled() {
            stat::stats().increment_hits();
        }
    }

    let json_data = marshal_entries(&results);
    let _ = ctx.write_all(&json_data);

    Ok(())
}
