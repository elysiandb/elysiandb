use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::ops::Deref;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use elysiandb::ariane::{self, Engine, LOG_FOLDER, MANIFEST_FILE, Options};
use elysiandb::cmd;
use elysiandb::durable::{DirEntry, File, Fs, FsError, OpenFlags};
use elysiandb::gocompat::errors::BoxError;
use elysiandb::gocompat::json::Value;
use elysiandb::hash::crc32c;
use elysiandb::journal;
use elysiandb::log;
use elysiandb::sync::Mutex;

use crate::fresh_segment::{docs, listed, loaded, long, manifest, point_at};
use crate::memfs::MemFs;
use crate::segment_start::{
    BEYOND, CUTS, EMPTY, FULL_DISK, LOST_START, REWRITTEN, SET_ASIDE, SETUPS, TORN_AT_START,
    UNLOADED, add_segment, confirmed, files_of, header_of, lose_the_start,
};
use crate::tempdir::TempDir;
use crate::unknown_records::{
    BATCH_HEADER, Captured, SEGMENT_HEADER, batches, checkpoint, flush, open, options, put, read,
    segment, write,
};

use State::{C, G, H, K, L, O, P, Q, T, V, W, X, Z};

const LSN_JUMP: u64 = 1 << 32;
const APART: u64 = 1000;
const LOTS: usize = 3;
const POSITIONS: usize = 4;
const FIRST_ADDED: u32 = 3;
const BLOCK: usize = 4 << 10;
const ROOM: i64 = -1;
const FULL: i64 = 0;
const INCOMPLETE: &str = "the log is incomplete";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    V,
    P,
    O,
    H,
    Z,
    L,
    C,
    W,
    X,
    K,
    Q,
    T,
    G,
}

const STATES: [State; 13] = [V, P, O, H, Z, L, C, W, X, K, Q, T, G];

impl State {
    fn removable(self) -> bool {
        matches!(self, V | P | O | H)
    }

    fn without_header(self) -> bool {
        matches!(self, V | P | O)
    }

    fn cut(self) -> bool {
        matches!(self, Z | C | K | Q | T | G)
    }

    fn holed(self) -> bool {
        matches!(self, T | G)
    }

    fn holds_data(self) -> bool {
        matches!(self, L | C | W | X | K | Q | T | G)
    }

    fn holds_a_whole_batch(self) -> bool {
        matches!(self, L | W | X | K | Q | T | G)
    }

    fn starts_with_a_following_batch(self) -> bool {
        matches!(self, W | K | Q | T)
    }

    fn takes_numbers(self) -> bool {
        matches!(self, W | X | K | Q | T)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Before {
    Healthy,
    Emptied,
    AtPoint,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refusal {
    Never,
    Optional,
    Required,
}

type Docs = BTreeMap<String, String>;
type Setup = (journal::Mode, bool);
type Files = Vec<(String, Vec<u8>)>;

const A2_LOADED_WITHOUT_ERROR: [[State; 2]; 2] = [[H, X], [W, X]];
const NO_ROOM_FOR_16_BYTES: [[State; 2]; 2] = [[V, Z], [P, Z]];
const STOPPED_AFTER_EACH_RENAME: [[State; 4]; 2] = [[V, Z, L, H], [V, L, C, H]];
const X_BEHIND_H_OR_W_LOADED_WITHOUT_ERROR: &str = "HHX HWX HXV HXP HXO HXH HXZ HXC HXW HXX HXK HXQ \
    WHX WWX WXV WXP WXO WXH WXZ WXC WXW WXX WXK WXQ";
const REFUSING_HEALTHY: &str = "TO TH GO GH VZH VLH VCH VXH VGH PZH PLH PCH PXH PGH HTO HTH HGO HGH LTO LTH WTO WTH WGO \
    WGH XTO XTH XGO XGH TOV TOP TOO TOH THV THP THO THH TZO TZH TLO TLH TCO TCH TXO TXH TGO \
    TGH GOV GOP GOO GOH GHV GHP GHO GHH GZO GZH GLO GLH GCO GCH GXO GXH GGO GGH";
const STARTING_HEALTHY: &str = "VZO VLO VCO VXO VGO PZO PLO PCO PXO PGO OZO OZH OLO OLH OCO OCH OXO OXH OGO OGH ZLO ZLH \
    ZCO ZCH ZXO ZXH ZGO ZGH LXO LXH LGO LGH CLO CLH CCO CCH CXO CXH CGO CGH KLO KLH KCO KCH \
    KXO KXH KGO KGH QLO QLH QCO QCH QXO QXH QGO QGH";
const REFUSING_EMPTIED: &str = "TO TH VZH VLH VCH PZH PLH PCH HTO HTH LTO LTH WTO WTH WGO WGH TOV TOP TOO TOH THV THP \
    THO THH TZO TZH TLO TLH TCO TCH TXO TXH TGO TGH";
const STARTING_EMPTIED: &str = "XO XH GO GH VZO VLO VCO VXO VXH VGO VGH PZO PLO PCO PXO PXH PGO PGH OZO OZH OLO OLH OCO \
    OCH OXO OXH OGO OGH HXO HXH HGO HGH ZLO ZLH ZCO ZCH ZXO ZXH ZGO ZGH LXO LXH LGO LGH CLO \
    CLH CCO CCH CXO CXH CGO CGH XOV XOP XOO XOH XHV XHP XHO XHH XZO XZH XLO XLH XCO XCH XWO \
    XWH XXO XXH XKO XKH XQO XQH XTO XTH XGO XGH KLO KLH KCO KCH KXO KXH KGO KGH QLO QLH QCO \
    QCH QXO QXH QGO QGH GOV GOP GOO GOH GHV GHP GHO GHH GZO GZH GLO GLH GCO GCH GXO GXH GGO \
    GGH";

fn a1_refusal_after_a_stopped_repair(before: Before, chain: &[State]) -> bool {
    let &[first, second] = chain else {
        return false;
    };
    first.without_header()
        && (matches!(second, Z | C | L) || (before == Before::Healthy && matches!(second, G | X)))
}

fn a3_no_warning_for_an_empty_last_file(before: Before, chain: &[State]) -> bool {
    let Some(&last) = chain.last() else {
        return false;
    };
    let after_an_empty_start =
        matches!(last, V | O) && (before != Before::Healthy || chain.contains(&L));
    let trailing = chain.len() - chain.iter().rev().take_while(|s| s.removable()).count();
    let run = &chain[trailing..];
    let behind_a_header = before == Before::Healthy
        && last == V
        && run.first() == Some(&H)
        && run.iter().all(|&s| matches!(s, H | V));
    after_an_empty_start || behind_a_header
}

fn kept_of(chain: &[State]) -> usize {
    chain.len() - chain.iter().rev().take_while(|s| s.removable()).count()
}

fn optional_refusal_as_the_removed_end_starts_with_o_or_h(chain: &[State]) -> bool {
    matches!(chain.get(kept_of(chain)), Some(O | H))
}

fn name_of(chain: &[State]) -> String {
    chain.iter().map(|state| format!("{state:?}")).collect()
}

fn refusing_and_starting(before: Before) -> (&'static str, &'static str) {
    if before == Before::Healthy {
        (REFUSING_HEALTHY, STARTING_HEALTHY)
    } else {
        (REFUSING_EMPTIED, STARTING_EMPTIED)
    }
}

fn accepted_x_right_after_a_healthy_n(before: Before, chain: &[State]) -> bool {
    before == Before::Healthy && chain.first() == Some(&X)
}

fn accepted_x_behind_h_or_w_after_a_healthy_n(before: Before, chain: &[State]) -> bool {
    before == Before::Healthy
        && X_BEHIND_H_OR_W_LOADED_WITHOUT_ERROR
            .split_whitespace()
            .any(|name| name == name_of(chain))
}

fn accepted_refusal_after_a_change(before: Before, chain: &[State]) -> bool {
    let &[V | P, middle, H] = chain else {
        return false;
    };
    matches!(middle, Z | L | C) || (before == Before::Healthy && matches!(middle, X | G))
}

fn changes_before_refusing_once_repaired_in_part(before: Before, chain: &[State]) -> bool {
    matches!(chain, &[first, second] if accepted_refusal_after_a_change(before, &[first, second, H]))
}

fn possible(chain: &[State]) -> bool {
    let mut stopped = false;
    for &state in chain {
        if stopped && state.starts_with_a_following_batch() {
            return false;
        }
        stopped |= state.cut() || state.without_header();
    }
    true
}

fn chains(length: usize) -> Vec<Vec<State>> {
    let mut found: Vec<Vec<State>> = vec![Vec::new()];
    for _ in 0..length {
        found = found
            .iter()
            .flat_map(|chain| {
                STATES.iter().map(move |&state| {
                    let mut next = chain.clone();
                    next.push(state);
                    next
                })
            })
            .collect();
    }
    found.retain(|chain| possible(chain));
    found
}

fn proven(rest: &[State]) -> bool {
    match rest.iter().position(|&s| s.holds_data() && s != L) {
        Some(at) => match rest[at] {
            X | G => false,
            C => !rest[at + 1..].iter().any(|s| s.holds_a_whole_batch()),
            _ => true,
        },
        None => true,
    }
}

struct Expected {
    loaded: Vec<usize>,
    blocking: Vec<usize>,
    refusal: Refusal,
    error: bool,
    warning: bool,
    muted: bool,
    x_waived: bool,
    x_behind_waived: bool,
    error_optional: bool,
    optional_by_the_end: bool,
    refused_after_a_change: bool,
}

fn expected(before: Before, chain: &[State]) -> Expected {
    let kept = kept_of(chain);
    let emptied = before != Before::Healthy;
    let mut loaded = vec![0; chain.len()];
    let mut blocking: Vec<usize> = Vec::new();
    let mut set_aside = false;
    let mut reached_last = false;
    if emptied && !proven(chain) {
        blocking.extend((0..kept).filter(|&j| chain[j].holds_data()));
    } else {
        for (i, &state) in chain.iter().enumerate() {
            reached_last = i + 1 == chain.len();
            match state {
                W | X | K | Q => loaded[i] = LOTS,
                T => loaded[i] = 1,
                _ => {}
            }
            if state == L && !proven(&chain[i + 1..]) {
                blocking.extend((i + 1..kept).filter(|&j| chain[j].holds_data()));
                break;
            }
            if state.cut() || (state.without_header() && i < kept) {
                set_aside = i + 1 < kept;
                if state.holed() {
                    blocking.push(i);
                }
                let cut = state.cut();
                blocking.extend((i + 1..kept).filter(|&j| {
                    if cut {
                        chain[j].holds_data()
                    } else {
                        !chain[j].removable()
                    }
                }));
                break;
            }
        }
    }
    let optional_by_the_end =
        !blocking.is_empty() && optional_refusal_as_the_removed_end_starts_with_o_or_h(chain);
    let refused_after_a_change = accepted_refusal_after_a_change(before, chain);
    let refusal = if blocking.is_empty() {
        Refusal::Never
    } else if optional_by_the_end {
        Refusal::Optional
    } else {
        Refusal::Required
    };
    let accepted =
        before == Before::Healthy && A2_LOADED_WITHOUT_ERROR.iter().any(|a| a[..] == *chain);
    let loss = emptied || set_aside || chain.iter().any(|&s| matches!(s, L | G | T));
    let x_waived = !loss && accepted_x_right_after_a_healthy_n(before, chain);
    let x_behind_waived = !loss && accepted_x_behind_h_or_w_after_a_healthy_n(before, chain);
    let error = loss || (chain.contains(&X) && !accepted && !x_waived && !x_behind_waived);
    let ends_loosely = reached_last && matches!(chain.last(), Some(K | Q | C | P | V | O));
    let muted = ends_loosely && a3_no_warning_for_an_empty_last_file(before, chain);
    let warning = ends_loosely && !muted;
    Expected {
        loaded,
        blocking,
        refusal,
        error,
        warning,
        muted,
        x_waived,
        x_behind_waived,
        error_optional: accepted || x_waived || x_behind_waived,
        optional_by_the_end,
        refused_after_a_change,
    }
}

struct Lot {
    offset: usize,
    lsn: u64,
    data: Vec<u8>,
}

fn lots_on_disk(dir: &Path, id: u32) -> Vec<Lot> {
    let data = read(&segment(dir, id));
    batches(dir, id)
        .into_iter()
        .map(|b| Lot {
            offset: b.offset,
            lsn: b.lsn,
            data: data[b.offset..b.offset + b.size].to_vec(),
        })
        .collect()
}

fn added_id(at: usize, i: usize) -> String {
    format!("p{at}-{i}")
}

fn donated() -> Vec<Vec<u8>> {
    let dir = TempDir::new();
    let opts = Options {
        segment_size: 1 << 20,
        ..options(dir.path())
    };
    let e = ariane::open(opts).unwrap_or_else(|err| panic!("cannot open the engine: {err}"));
    put(&e, "warm", "warm");
    for at in 0..POSITIONS {
        for i in 0..LOTS {
            put(&e, &added_id(at, i), &long("added"));
        }
    }
    flush(&e);
    e.abandon();
    let found = lots_on_disk(dir.path(), 1);
    assert!(found.len() > POSITIONS * LOTS);
    let skipped = found.len() - POSITIONS * LOTS;
    let lots: Vec<Vec<u8>> = found
        .into_iter()
        .skip(skipped)
        .map(|lot| lot.data)
        .collect();
    for lot in &lots {
        assert_eq!(lot[12..16], 1u32.to_le_bytes(), "one record in a batch");
    }
    lots
}

fn numbered(lot: &[u8], lsn: u64) -> Vec<u8> {
    let mut out = lot.to_vec();
    out[BATCH_HEADER + 1..BATCH_HEADER + 9].copy_from_slice(&lsn.to_le_bytes());
    let sum = crc32c::checksum(&out[BATCH_HEADER..]);
    out[8..12].copy_from_slice(&sum.to_le_bytes());
    out
}

fn numbered_from(lots: &[Vec<u8>], first: u64) -> Vec<Vec<u8>> {
    lots.iter()
        .zip(first..)
        .map(|(lot, lsn)| numbered(lot, lsn))
        .collect()
}

fn zeroed(mut data: Vec<u8>, at: usize, length: usize) -> Vec<u8> {
    data[at..at + length].fill(0);
    data
}

struct Laid {
    data: Vec<u8>,
    whole: Vec<Vec<u8>>,
}

fn laid(state: State, id: u32, lots: &[Vec<u8>], cut: usize) -> Laid {
    let header = header_of(id);
    let mut full = header.clone();
    for lot in lots {
        full.extend_from_slice(lot);
    }
    let (data, whole): (Vec<u8>, &[usize]) = match state {
        V => (Vec::new(), &[]),
        P => (header[..10].to_vec(), &[]),
        O => (vec![0; BLOCK], &[]),
        H => (header, &[]),
        Z => {
            let mut data = header;
            data.resize(BLOCK, 0);
            (data, &[])
        }
        L => {
            assert!(full.len() - lots[2].len() >= LOST_START, "no whole batch");
            (zeroed(full, 0, LOST_START), &[2])
        }
        C => (full[..cut].to_vec(), &[]),
        W | X => (full, &[0, 1, 2]),
        K => ([&full[..], &lots[0][..20]].concat(), &[0, 1, 2]),
        Q => {
            let size = full.len() + LOST_START;
            full.resize(size, 0);
            (full, &[0, 1, 2])
        }
        T => (
            zeroed(full, SEGMENT_HEADER + lots[0].len(), lots[1].len()),
            &[0, 2],
        ),
        G => (zeroed(full, SEGMENT_HEADER, lots[0].len()), &[1, 2]),
    };
    Laid {
        data,
        whole: whole.iter().map(|&i| lots[i].clone()).collect(),
    }
}

struct Prepared {
    mem: MemFs,
    docs: Docs,
    last: u64,
    whole: Vec<Vec<u8>>,
}

struct Folder {
    dir: TempDir,
    donor: Vec<Vec<u8>>,
    healthy: Prepared,
    emptied: Prepared,
    at_point: Prepared,
}

impl Folder {
    fn new() -> Folder {
        let dir = TempDir::new();
        let path = dir.path();
        let e = open(path);
        put(&e, "a", "first");
        checkpoint(&e);
        let mut written = 0;
        while !listed(path).contains(&2) {
            put(&e, &format!("k{written}"), &long("kept"));
            written += 1;
        }
        for i in 0..3 {
            put(&e, &format!("u{i}"), &long("unconfirmed"));
        }
        flush(&e);
        e.abandon();

        let lots = lots_on_disk(path, 2);
        let last_of_n = lots
            .last()
            .map(|lot| lot.lsn)
            .unwrap_or_else(|| panic!("no batch in N"));
        let last_before_n = batches(path, 1)
            .last()
            .map(|b| b.lsn)
            .unwrap_or_else(|| panic!("no batch before N"));

        let mut ordered = vec![("a".to_string(), "first".to_string())];
        ordered.extend((0..written).map(|i| (format!("k{i}"), long("kept"))));
        ordered.extend((0..3).map(|i| (format!("u{i}"), long("unconfirmed"))));
        let before_n: Docs = ordered[..ordered.len() - lots.len()]
            .iter()
            .cloned()
            .collect();
        let first: Docs = ordered[..1].iter().cloned().collect();
        let all: Docs = ordered.into_iter().collect();

        let healthy = Prepared {
            mem: loaded(path),
            docs: all,
            last: last_of_n,
            whole: lots.iter().map(|lot| lot.data.clone()).collect(),
        };
        let left: Vec<Vec<u8>> = lots
            .iter()
            .filter(|lot| lot.offset >= LOST_START)
            .map(|lot| lot.data.clone())
            .collect();
        assert!(!left.is_empty());
        lose_the_start(&segment(path, 2));
        let emptied = Prepared {
            mem: loaded(path),
            docs: before_n,
            last: last_before_n,
            whole: left.clone(),
        };
        point_at(path, 2, SEGMENT_HEADER);
        let at_point = Prepared {
            mem: loaded(path),
            docs: first,
            last: manifest(path).lsn,
            whole: left,
        };

        Folder {
            donor: donated(),
            healthy,
            emptied,
            at_point,
            dir,
        }
    }

    fn prepared(&self, before: Before) -> &Prepared {
        match before {
            Before::Healthy => &self.healthy,
            Before::Emptied => &self.emptied,
            Before::AtPoint => &self.at_point,
        }
    }

    fn lots(&self, at: usize, first: u64) -> Vec<Vec<u8>> {
        numbered_from(&self.donor[at * LOTS..(at + 1) * LOTS], first)
    }
}

struct Arranged {
    mem: MemFs,
    files: Vec<Vec<u8>>,
    whole: Vec<Vec<u8>>,
    docs: Docs,
    expected: Expected,
}

fn arranged(folder: &Folder, before: Before, chain: &[State], cut: usize) -> Arranged {
    let dir = folder.dir.path();
    let prepared = folder.prepared(before);
    let expected = expected(before, chain);
    let built = prepared.mem.after_process_crash();
    let mut docs = prepared.docs.clone();
    let mut whole = prepared.whole.clone();
    let mut files = Vec::new();
    let mut number = prepared.last;
    for (at, &state) in chain.iter().enumerate() {
        let apart = if state == X { APART } else { 0 };
        let first = number + 1 + LSN_JUMP + apart;
        if state.takes_numbers() {
            number = first + LOTS as u64 - 1;
        }
        let id = FIRST_ADDED + at as u32;
        let file = laid(state, id, &folder.lots(at, first), cut);
        add_segment(dir, &built, id, &file.data);
        whole.extend(file.whole);
        docs.extend((0..expected.loaded[at]).map(|i| (added_id(at, i), long("added"))));
        files.push(file.data);
    }
    Arranged {
        mem: built.after_process_crash(),
        files,
        whole,
        docs,
        expected,
    }
}

thread_local!(static LINES: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) });

struct PerThread;

impl Write for PerThread {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        LINES.with(|lines| lines.borrow_mut().extend_from_slice(buf));
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Capture;

impl Capture {
    fn start() -> Capture {
        let _ = log::configure(&log::Options::default());
        log::set_output(Some(Box::new(PerThread)), false);
        Capture
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        log::set_output(None, false);
        let _ = log::configure(&log::Options::default());
    }
}

struct Opened(Arc<Engine>);

impl Deref for Opened {
    type Target = Engine;

    fn deref(&self) -> &Engine {
        &self.0
    }
}

impl Drop for Opened {
    fn drop(&mut self) {
        self.0.abandon();
    }
}

fn setup_options(dir: &Path, fs: Arc<dyn Fs>, (mode, recovery): Setup) -> Options {
    Options {
        fs: Some(fs),
        durability: mode,
        legacy_recovery: recovery,
        ..options(dir)
    }
}

fn start_on(opts: Options) -> Result<Opened, String> {
    ariane::open(opts)
        .map(Opened)
        .map_err(|err| err.to_string())
}

fn attempt(
    dir: &Path,
    from: &MemFs,
    setup: Setup,
    quota: i64,
) -> (MemFs, Result<Opened, String>, String) {
    let mem = from.after_process_crash();
    mem.set_quota(quota);
    LINES.with(|lines| lines.borrow_mut().clear());
    let result = start_on(setup_options(dir, Arc::new(mem.clone()), setup));
    mem.set_quota(ROOM);
    let logged = LINES.with(|lines| String::from_utf8_lossy(&lines.borrow()).into_owned());
    (mem, result, logged)
}

fn quota_of(full: bool) -> i64 {
    if full { FULL } else { ROOM }
}

fn ensure(holds: bool, reason: impl FnOnce() -> String) -> Result<(), String> {
    if holds { Ok(()) } else { Err(reason()) }
}

fn held(e: &Engine) -> Docs {
    docs(e)
        .into_iter()
        .map(|(id, doc)| {
            let body = match doc.get("body") {
                Some(Value::String(body)) => body.clone(),
                _ => String::new(),
            };
            (String::from_utf8_lossy(&id).into_owned(), body)
        })
        .collect()
}

fn same(e: &Engine, wanted: &Docs, when: &str) -> Result<(), String> {
    let found = held(e);
    let missing: Vec<&String> = wanted
        .iter()
        .filter(|(id, body)| found.get(*id) != Some(*body))
        .map(|(id, _)| id)
        .collect();
    let unexpected: Vec<&String> = found
        .keys()
        .filter(|id| !wanted.contains_key(*id))
        .collect();
    ensure(missing.is_empty() && unexpected.is_empty(), || {
        format!("{when}: missing {missing:?}, unexpected {unexpected:?}")
    })
}

fn kept_whole(dir: &Path, mem: &MemFs, whole: &[Vec<u8>]) -> Result<(), String> {
    let files = files_of(mem, &dir.join(LOG_FOLDER));
    for (at, lot) in whole.iter().enumerate() {
        let found = files
            .iter()
            .any(|(_, data)| data.windows(lot.len()).any(|w| w == lot.as_slice()));
        ensure(found, || {
            let names: Vec<&String> = files.iter().map(|(name, _)| name).collect();
            format!("whole batch {at} is in no log file: {names:?}")
        })?;
    }
    Ok(())
}

fn unchanged_but(before: &Files, after: &Files, extra: &[u8]) -> Result<(), String> {
    for (name, data) in before {
        ensure(after.iter().any(|(n, d)| n == name && d == data), || {
            format!("the refused start changed {name}")
        })?;
    }
    let added: Vec<&(String, Vec<u8>)> = after
        .iter()
        .filter(|(name, _)| !before.iter().any(|(old, _)| old == name))
        .collect();
    ensure(
        added.len() <= 1
            && added
                .iter()
                .all(|(_, data)| data.is_empty() || data.as_slice() == extra),
        || {
            let names: Vec<&String> = added.iter().map(|(name, _)| name).collect();
            format!("the refused start added {names:?}")
        },
    )
}

fn unchanged(before: &Files, after: &Files) -> Result<(), String> {
    unchanged_but(before, after, &[])
}

fn original_of(name: &str) -> Option<&str> {
    let (original, copy) = name.rsplit_once(".damaged")?;
    let numbered = copy
        .strip_prefix('.')
        .is_some_and(|number| number.parse::<u32>().is_ok());
    (copy.is_empty() || numbered).then_some(original)
}

fn kept_as_they_were(dir: &Path, before: &Files, after: &Files) -> Result<(), String> {
    for (name, data) in after {
        let Some(original) = original_of(name) else {
            continue;
        };
        ensure(
            before
                .iter()
                .any(|(n, d)| (n == original || n == name) && d == data),
            || format!("{name} is not its original"),
        )?;
    }
    let first = segment(dir, FIRST_ADDED).display().to_string();
    for (name, data) in before.iter().filter(|(name, _)| *name != first) {
        ensure(
            after
                .iter()
                .any(|(n, d)| (n == name || original_of(n) == Some(name.as_str())) && d == data),
            || format!("{name} is not kept as it was"),
        )?;
    }
    Ok(())
}

fn two_more_full_starts(
    dir: &Path,
    mut mem: MemFs,
    setup: Setup,
    wanted: &Docs,
) -> Result<MemFs, String> {
    for round in 2..=3 {
        let names = mem.list(dir);
        let (next, result, _) = attempt(dir, &mem, setup, FULL);
        if let Ok(e) = result {
            same(&e, wanted, &format!("full disk start {round}"))?;
        }
        let added: Vec<String> = next
            .list(dir)
            .into_iter()
            .filter(|name| !names.contains(name))
            .collect();
        ensure(added.is_empty(), || {
            format!("full disk start {round} added {added:?}")
        })?;
        mem = next;
    }
    Ok(mem)
}

fn no_room(err: &str) -> bool {
    err.to_lowercase().contains("space") || err.contains("disk is full")
}

fn check_of(dir: &Path, from: &MemFs) -> (i32, String) {
    let out = Captured::default();
    let opts = setup_options(dir, Arc::new(from.after_process_crash()), SETUPS[0]);
    let code = cmd::check_worker(opts, out.sink());
    (code, out.text())
}

fn reports(
    expected: &Expected,
    full: bool,
    logged: &str,
    checked: Option<&(i32, String)>,
) -> Result<(), String> {
    let errors: Vec<&str> = logged
        .lines()
        .filter(|line| line.contains(" level=ERROR "))
        .collect();
    let lost = errors
        .iter()
        .any(|line| line.contains(UNLOADED) || line.contains(SET_ASIDE));
    let ended = logged
        .lines()
        .filter(|line| line.contains(" level=WARN "))
        .any(|line| line.contains(TORN_AT_START) || line.contains(EMPTY));
    ensure(!expected.error || lost, || {
        format!("no ERROR for what is not proven or not loaded: {logged}")
    })?;
    let extra: Vec<&&str> = errors
        .iter()
        .filter(|line| !(full && line.contains("checkpoint failed")))
        .collect();
    ensure(
        expected.error || expected.error_optional || extra.is_empty(),
        || format!("an ERROR that is not expected: {extra:?}"),
    )?;
    ensure(!expected.warning || ended, || {
        format!("no WARN for the end of the log: {logged}")
    })?;
    if let Some((code, text)) = checked {
        ensure(!lost || *code != cmd::EXIT_DONE, || {
            format!("the check says all is well, the start does not: {text}")
        })?;
        let quiet = !lost && !ended && !logged.contains(REWRITTEN) && !logged.contains(BEYOND);
        ensure(!quiet || *code == cmd::EXIT_DONE, || {
            format!("the start reports nothing, the check gives {code}: {text}")
        })?;
    }
    Ok(())
}

#[derive(Debug)]
struct Case {
    before: Before,
    chain: Vec<State>,
    setup: Setup,
    full: bool,
    cut: usize,
}

fn cases(befores: &[Before], chains: &[Vec<State>], setups: &[Setup]) -> Vec<Case> {
    let mut found = Vec::new();
    for &before in befores {
        for (number, chain) in chains.iter().enumerate() {
            for (at, &setup) in setups.iter().enumerate() {
                for full in [false, true] {
                    let turn = if setups.len() == 1 {
                        number
                    } else {
                        at + at / 2
                    };
                    found.push(Case {
                        before,
                        chain: chain.clone(),
                        setup,
                        full,
                        cut: CUTS[turn % CUTS.len()],
                    });
                }
            }
        }
    }
    found
}

fn cut_off(mem: &MemFs, mode: journal::Mode) -> MemFs {
    if mode == journal::Mode::Sync {
        mem.after_power_loss()
    } else {
        mem.after_process_crash()
    }
}

fn run_case(folder: &Folder, case: &Case) -> Result<(), String> {
    let dir = folder.dir.path();
    let a = arranged(folder, case.before, &case.chain, case.cut);
    let checked = (!case.full && case.setup == SETUPS[0]).then(|| check_of(dir, &a.mem));
    let before = files_of(&a.mem, dir);
    let (mut mem, result, logged) = attempt(dir, &a.mem, case.setup, quota_of(case.full));
    let mut full = case.full;
    if full && a.expected.optional_by_the_end {
        let listed = refusing_and_starting(case.before)
            .0
            .split_whitespace()
            .any(|name| name == name_of(&case.chain));
        ensure(result.is_err() == listed, || {
            format!(
                "listed as refusing on a full disk: {listed}, refused: {}",
                result.is_err()
            )
        })?;
    }
    let e = match result {
        Ok(e) => {
            let must_refuse =
                a.expected.refusal == Refusal::Required || a.expected.refused_after_a_change;
            ensure(!full || !must_refuse, || {
                "started, but a refusal on a full disk is expected".to_string()
            })?;
            reports(&a.expected, full, &logged, checked.as_ref())?;
            e
        }
        Err(err) => {
            ensure(full && a.expected.refusal != Refusal::Never, || {
                format!("refused: {err}")
            })?;
            ensure(no_room(&err), || {
                format!("refused for another reason: {err}")
            })?;
            let after = files_of(&mem, dir);
            let refused = if a.expected.refused_after_a_change {
                kept_as_they_were(dir, &before, &after)?;
                let refused = two_more_full_starts(dir, mem, case.setup, &a.docs)?;
                kept_as_they_were(dir, &before, &files_of(&refused, dir))?;
                refused
            } else {
                unchanged(&before, &after)?;
                mem
            };
            kept_whole(dir, &refused, &a.whole)?;
            let (next, result, _) = attempt(dir, &refused, case.setup, ROOM);
            mem = next;
            full = false;
            result.map_err(|err| format!("refused with room after a refusal: {err}"))?
        }
    };
    same(&e, &a.docs, "first start")?;
    drop(e);
    kept_whole(dir, &mem, &a.whole)?;

    let (mem, result, _) = attempt(dir, &mem, case.setup, quota_of(full));
    let e = result.map_err(|err| format!("second start refused: {err}"))?;
    same(&e, &a.docs, "second start")?;
    let mut written = Vec::new();
    confirmed(&e, "after", &mut written);
    drop(e);
    kept_whole(dir, &mem, &a.whole)?;
    let mut docs = a.docs.clone();
    docs.extend(written);

    let image = cut_off(&mem, case.setup.0);
    let (mem, result, _) = attempt(dir, &image, case.setup, quota_of(full));
    let e = result.map_err(|err| format!("start after the cut refused: {err}"))?;
    same(&e, &docs, "start after the cut")?;
    drop(e);

    let (mem, result, _) = attempt(dir, &mem, case.setup, ROOM);
    let e = result.map_err(|err| format!("last start refused: {err}"))?;
    same(&e, &docs, "last start")?;
    drop(e);
    kept_whole(dir, &mem, &a.whole)
}

fn panicked(payload: Box<dyn std::any::Any + Send>) -> String {
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_string()))
        .unwrap_or_else(|| "panic".to_string())
}

fn swept<I: std::fmt::Debug + Sync>(
    cases: &[I],
    run: impl Fn(&Folder, &I) -> Result<(), String> + Sync,
) {
    let _serial = crate::serial();
    let _capture = Capture::start();
    let next = AtomicUsize::new(0);
    let failures: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let threads = thread::available_parallelism().map_or(1, |n| n.get().min(8));
    thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                let folder = Folder::new();
                while let Some(case) = cases.get(next.fetch_add(1, Ordering::SeqCst)) {
                    let outcome = catch_unwind(AssertUnwindSafe(|| run(&folder, case)))
                        .unwrap_or_else(|payload| Err(panicked(payload)));
                    if let Err(reason) = outcome {
                        failures.lock().push(format!("{case:?}: {reason}"));
                    }
                }
            });
        }
    });
    let mut failures = failures.lock().clone();
    failures.sort();
    assert!(
        failures.is_empty(),
        "{} of {} combinations fail:\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n")
    );
}

fn matching(
    before: Before,
    lengths: &[usize],
    applies: impl Fn(&Expected) -> bool,
) -> Vec<Vec<State>> {
    lengths
        .iter()
        .flat_map(|&length| chains(length))
        .filter(|chain| applies(&expected(before, chain)))
        .collect()
}

#[test]
fn each_named_exception_covers_exactly_these_chains() {
    let optional = |e: &Expected| e.refusal == Refusal::Optional;
    let muted = |e: &Expected| e.muted;
    let short = [0, 1, 2];

    assert_eq!(
        matching(Before::Healthy, &short, optional),
        [vec![T, O], vec![T, H], vec![G, O], vec![G, H]]
    );
    assert_eq!(
        matching(Before::Emptied, &short, optional),
        [
            vec![X, O],
            vec![X, H],
            vec![T, O],
            vec![T, H],
            vec![G, O],
            vec![G, H],
        ]
    );
    assert_eq!(matching(Before::Healthy, &[3], optional).len(), 116);
    assert_eq!(matching(Before::Emptied, &[3], optional).len(), 140);

    assert_eq!(
        matching(Before::Healthy, &short, muted),
        [vec![H, V], vec![L, V], vec![L, O]]
    );
    assert_eq!(
        matching(Before::Emptied, &short, muted),
        [
            vec![V],
            vec![O],
            vec![V, V],
            vec![V, O],
            vec![P, V],
            vec![P, O],
            vec![O, V],
            vec![O, O],
            vec![H, V],
            vec![H, O],
            vec![L, V],
            vec![L, O],
            vec![W, V],
            vec![W, O],
        ]
    );
    assert_eq!(matching(Before::Healthy, &[3], muted).len(), 22);
    assert_eq!(matching(Before::Emptied, &[3], muted).len(), 62);

    let x_waived = |e: &Expected| e.x_waived;
    assert_eq!(
        matching(Before::Healthy, &short, x_waived),
        [
            vec![X],
            vec![X, V],
            vec![X, P],
            vec![X, O],
            vec![X, H],
            vec![X, Z],
            vec![X, C],
            vec![X, W],
            vec![X, X],
            vec![X, K],
            vec![X, Q],
        ]
    );
    assert_eq!(matching(Before::Healthy, &[3], x_waived).len(), 58);
    assert!(matching(Before::Emptied, &[0, 1, 2, 3], x_waived).is_empty());

    let x_behind_waived = |e: &Expected| e.x_behind_waived;
    let found: Vec<String> = matching(Before::Healthy, &[0, 1, 2, 3], x_behind_waived)
        .iter()
        .map(|chain| name_of(chain))
        .collect();
    let named: Vec<&str> = X_BEHIND_H_OR_W_LOADED_WITHOUT_ERROR
        .split_whitespace()
        .collect();
    assert_eq!(named.len(), 24);
    assert_eq!(found, named);
    assert!(matching(Before::Emptied, &[0, 1, 2, 3], x_behind_waived).is_empty());

    let all = [0, 1, 2, 3];
    let by_the_end = |e: &Expected| e.optional_by_the_end;
    for (before, refusing_count, starting_count) in
        [(Before::Healthy, 64, 56), (Before::Emptied, 34, 112)]
    {
        let (refusing, starting) = refusing_and_starting(before);
        assert_eq!(refusing.split_whitespace().count(), refusing_count);
        assert_eq!(starting.split_whitespace().count(), starting_count);
        let mut named: Vec<&str> = refusing
            .split_whitespace()
            .chain(starting.split_whitespace())
            .collect();
        named.sort_unstable();
        let mut found: Vec<String> = matching(before, &all, by_the_end)
            .iter()
            .map(|chain| name_of(chain))
            .collect();
        found.sort_unstable();
        assert_eq!(found, named);
    }

    let changed = |e: &Expected| e.refused_after_a_change;
    assert_eq!(
        matching(Before::Healthy, &all, changed),
        [
            vec![V, Z, H],
            vec![V, L, H],
            vec![V, C, H],
            vec![V, X, H],
            vec![V, G, H],
            vec![P, Z, H],
            vec![P, L, H],
            vec![P, C, H],
            vec![P, X, H],
            vec![P, G, H],
        ]
    );
    assert_eq!(
        matching(Before::Emptied, &all, changed),
        [
            vec![V, Z, H],
            vec![V, L, H],
            vec![V, C, H],
            vec![P, Z, H],
            vec![P, L, H],
            vec![P, C, H],
        ]
    );
}

#[test]
fn every_chain_of_up_to_two_files_starts_or_refuses_as_the_rule_says() {
    let found: Vec<Vec<State>> = (0..=2).flat_map(chains).collect();
    assert_eq!(found.len(), 147);
    swept(
        &cases(&[Before::Healthy, Before::Emptied], &found, &SETUPS),
        run_case,
    );
}

#[test]
fn an_emptied_file_at_the_checkpoint_place_is_like_any_other() {
    let found: Vec<Vec<State>> = (0..=1).flat_map(chains).collect();
    swept(&cases(&[Before::AtPoint], &found, &SETUPS), run_case);
}

#[test]
#[ignore = "too long for every run: run once before a merge"]
fn every_chain_of_three_files_starts_or_refuses_as_the_rule_says() {
    let found = chains(3);
    assert_eq!(found.len(), 1261);
    swept(
        &cases(&[Before::Healthy, Before::Emptied], &found, &SETUPS[..1]),
        run_case,
    );
}

#[derive(Default)]
struct Recorded {
    images: Vec<MemFs>,
    inside: bool,
    done: bool,
}

#[derive(Clone)]
struct Recording {
    mem: MemFs,
    log: PathBuf,
    seen: Arc<Mutex<Recorded>>,
}

impl Recording {
    fn over(mem: &MemFs, log: PathBuf) -> Recording {
        Recording {
            mem: mem.clone(),
            log,
            seen: Arc::new(Mutex::new(Recorded::default())),
        }
    }

    fn before(&self, path: &Path) {
        let mut seen = self.seen.lock();
        let inside = path.starts_with(&self.log);
        if seen.done || (!inside && !seen.inside) {
            return;
        }
        seen.inside = true;
        seen.images.push(self.mem.after_process_crash());
        seen.images.push(self.mem.after_power_loss());
        seen.done = !inside;
    }

    fn images(&self) -> Vec<MemFs> {
        let mut seen = self.seen.lock();
        if !seen.done {
            seen.images.push(self.mem.after_process_crash());
            seen.images.push(self.mem.after_power_loss());
            seen.done = true;
        }
        std::mem::take(&mut seen.images)
    }
}

struct RecordingFile {
    file: Arc<dyn File>,
    path: PathBuf,
    fs: Recording,
}

impl Fs for Recording {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        if flags.contains(OpenFlags::CREATE) || flags.contains(OpenFlags::TRUNC) {
            self.before(path);
        }
        Ok(Arc::new(RecordingFile {
            file: self.mem.open_file(path, flags, mode)?,
            path: path.to_path_buf(),
            fs: self.clone(),
        }))
    }

    fn remove(&self, path: &Path) -> Result<(), FsError> {
        self.before(path);
        self.mem.remove(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        self.before(from);
        self.mem.rename(from, to)
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<DirEntry>, FsError> {
        self.mem.read_dir(path)
    }

    fn mkdir_all(&self, path: &Path, mode: u32) -> Result<(), FsError> {
        self.mem.mkdir_all(path, mode)
    }

    fn sync_dir(&self, path: &Path) -> Result<(), FsError> {
        self.before(path);
        self.mem.sync_dir(path)
    }
}

impl File for RecordingFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        self.file.read_at(buf, off)
    }

    fn write_at(&self, buf: &[u8], off: u64) -> (usize, Option<FsError>) {
        self.fs.before(&self.path);
        self.file.write_at(buf, off)
    }

    fn sync(&self) -> Result<(), FsError> {
        self.fs.before(&self.path);
        self.file.sync()
    }

    fn truncate(&self, size: u64) -> Result<(), FsError> {
        self.fs.before(&self.path);
        self.file.truncate(size)
    }

    fn close(&self) -> Result<(), FsError> {
        self.file.close()
    }

    fn size(&self) -> Result<u64, FsError> {
        self.file.size()
    }
}

#[derive(Debug)]
struct Stopped {
    before: Before,
    chain: Vec<State>,
}

fn still_blocked(dir: &Path, files: &Files, a: &Arranged) -> bool {
    a.expected.blocking.iter().any(|&at| {
        let name = segment(dir, FIRST_ADDED + at as u32).display().to_string();
        files
            .iter()
            .any(|(n, data)| *n == name && *data == a.files[at])
    })
}

type Tail = (String, Vec<u8>);

fn unchanged_but_for_the_tail(
    before: &Files,
    after: &Files,
    tail: Option<&Tail>,
) -> Result<(), String> {
    let Some((copy, end)) = tail else {
        return unchanged(before, after);
    };
    let tmp = format!("{copy}.tmp");
    let being_written =
        |name: &String, data: &Vec<u8>| *name == tmp && (data.is_empty() || data == end);
    let made = |name: &String, data: &Vec<u8>| {
        name == copy && !before.iter().any(|(old, _)| old == copy) && data == end
    };
    let kept_before: Files = before
        .iter()
        .filter(|(name, data)| !being_written(name, data))
        .cloned()
        .collect();
    let kept_after: Files = after
        .iter()
        .filter(|(name, data)| !being_written(name, data) && !made(name, data))
        .cloned()
        .collect();
    unchanged(&kept_before, &kept_after)
}

fn no_tail_left_half_written(dir: &Path, mem: &MemFs, tail: Option<&Tail>) -> Result<(), String> {
    let Some((copy, _)) = tail else {
        return Ok(());
    };
    let tmp = format!("{copy}.tmp");
    ensure(
        !files_of(mem, dir).iter().any(|(name, _)| *name == tmp),
        || format!("{tmp} is still there after a start with room"),
    )
}

fn refused_three_times(
    dir: &Path,
    mut mem: MemFs,
    setup: Setup,
    before: &Files,
    tail: Option<&Tail>,
) -> Result<MemFs, String> {
    unchanged_but_for_the_tail(before, &files_of(&mem, dir), tail)?;
    for round in 2..=3 {
        let (next, result, _) = attempt(dir, &mem, setup, FULL);
        ensure(result.is_err(), || {
            format!("full disk start {round} opens after a refusal")
        })?;
        drop(result);
        unchanged_but_for_the_tail(before, &files_of(&next, dir), tail)?;
        mem = next;
    }
    Ok(mem)
}

fn refused_three_times_after_a_change(
    dir: &Path,
    mut mem: MemFs,
    setup: Setup,
    original: &Files,
) -> Result<MemFs, String> {
    kept_as_they_were(dir, original, &files_of(&mem, dir))?;
    for round in 2..=3 {
        let names = mem.list(dir);
        let (next, result, _) = attempt(dir, &mem, setup, FULL);
        ensure(result.is_err(), || {
            format!("full disk start {round} opens after a refusal")
        })?;
        drop(result);
        let added: Vec<String> = next
            .list(dir)
            .into_iter()
            .filter(|name| !names.contains(name))
            .collect();
        ensure(added.is_empty(), || {
            format!("full disk start {round} added {added:?}")
        })?;
        kept_as_they_were(dir, original, &files_of(&next, dir))?;
        mem = next;
    }
    Ok(mem)
}

fn run_stopped(folder: &Folder, case: &Stopped) -> Result<(), String> {
    let dir = folder.dir.path();
    let setup = SETUPS[0];
    let a = arranged(folder, case.before, &case.chain, CUTS[1]);
    let mem = a.mem.after_process_crash();
    let recording = Recording::over(&mem, dir.join(LOG_FOLDER));
    let e = start_on(setup_options(dir, Arc::new(recording.clone()), setup))
        .map_err(|err| format!("recorded start refused: {err}"))?;
    let images = recording.images();
    drop(e);

    let listed_in_a1 = a1_refusal_after_a_stopped_repair(case.before, &case.chain);
    let changing = changes_before_refusing_once_repaired_in_part(case.before, &case.chain);
    let fresh = FIRST_ADDED + case.chain.len() as u32;
    let fresh_name = segment(dir, fresh).display().to_string();
    let original = files_of(&a.mem, dir);
    let tail: Option<Tail> = case.chain.iter().position(|s| s.holed()).map(|at| {
        let name = segment(dir, FIRST_ADDED + at as u32);
        let before_the_hole = if case.chain[at] == T {
            folder.donor[at * LOTS].len()
        } else {
            0
        };
        (
            format!("{}.tail.damaged", name.display()),
            a.files[at][SEGMENT_HEADER + before_the_hole..].to_vec(),
        )
    });
    let tail = tail.as_ref();
    let mut a1_seen = false;
    let mut done: Vec<Files> = Vec::new();
    for (step, image) in images.iter().enumerate() {
        let before = files_of(image, dir);
        if done.contains(&before) {
            continue;
        }
        done.push(before.clone());
        let when = format!("stop image {step}");

        let (mem, result, _) = attempt(dir, image, setup, ROOM);
        let e = result.map_err(|err| format!("{when}: refused with room: {err}"))?;
        same(&e, &a.docs, &when)?;
        drop(e);
        kept_whole(dir, &mem, &a.whole).map_err(|err| format!("{when}: {err}"))?;
        no_tail_left_half_written(dir, &mem, tail).map_err(|err| format!("{when}: {err}"))?;

        let (mem, result, _) = attempt(dir, image, setup, FULL);
        match result {
            Ok(e) => {
                same(&e, &a.docs, &format!("{when}, full disk"))?;
                drop(e);
                kept_whole(dir, &mem, &a.whole).map_err(|err| format!("{when}: {err}"))?;
            }
            Err(err) => {
                ensure(listed_in_a1 || still_blocked(dir, &before, &a), || {
                    format!("{when}: refused on a full disk outside every list: {err}")
                })?;
                ensure(no_room(&err), || {
                    format!("{when}: refused for another reason: {err}")
                })?;
                a1_seen |= listed_in_a1 && !still_blocked(dir, &before, &a);
                let headed = before
                    .iter()
                    .any(|(name, data)| *name == fresh_name && *data == header_of(fresh));
                let left_empty = changing
                    && before
                        .iter()
                        .any(|(name, data)| *name == fresh_name && data.is_empty());
                let mem = if changing && headed {
                    refused_three_times_after_a_change(dir, mem, setup, &original)
                } else {
                    refused_three_times(dir, mem, setup, &before, tail)
                }
                .map_err(|err| format!("{when}: {err}"))?;
                ensure(!left_empty || files_of(&mem, dir) == before, || {
                    format!("{when}: the fresh file was left empty, the folder changed")
                })?;
                let (mem, result, _) = attempt(dir, &mem, setup, ROOM);
                let e = result
                    .map_err(|err| format!("{when}: refused with room after three: {err}"))?;
                same(&e, &a.docs, &when)?;
                drop(e);
                kept_whole(dir, &mem, &a.whole).map_err(|err| format!("{when}: {err}"))?;
                no_tail_left_half_written(dir, &mem, tail)
                    .map_err(|err| format!("{when}: {err}"))?;
            }
        }
    }
    ensure(!listed_in_a1 || a1_seen, || {
        "listed in A1 but never refused".to_string()
    })
}

#[test]
fn every_stop_of_a_repair_of_up_to_two_files_ends_the_same() {
    let mut found = Vec::new();
    for before in [Before::Healthy, Before::Emptied] {
        for length in 0..=2 {
            found.extend(
                chains(length)
                    .into_iter()
                    .map(|chain| Stopped { before, chain }),
            );
        }
    }
    let listed_in_a1 = found
        .iter()
        .filter(|case| a1_refusal_after_a_stopped_repair(case.before, &case.chain))
        .count();
    assert_eq!(listed_in_a1, 24);
    let changing = found
        .iter()
        .filter(|case| changes_before_refusing_once_repaired_in_part(case.before, &case.chain))
        .count();
    assert_eq!(changing, 16);
    swept(&found, run_stopped);
}

struct Renaming {
    mem: MemFs,
    log: PathBuf,
    images: Arc<Mutex<Vec<MemFs>>>,
}

impl Fs for Renaming {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        self.mem.open_file(path, flags, mode)
    }

    fn remove(&self, path: &Path) -> Result<(), FsError> {
        self.mem.remove(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        self.mem.rename(from, to)?;
        if from.starts_with(&self.log) {
            let mut images = self.images.lock();
            images.push(self.mem.after_process_crash());
            images.push(self.mem.after_power_loss());
        }
        Ok(())
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<DirEntry>, FsError> {
        self.mem.read_dir(path)
    }

    fn mkdir_all(&self, path: &Path, mode: u32) -> Result<(), FsError> {
        self.mem.mkdir_all(path, mode)
    }

    fn sync_dir(&self, path: &Path) -> Result<(), FsError> {
        self.mem.sync_dir(path)
    }
}

fn middles_are_whole(dir: &Path, mem: &MemFs, files: &[Vec<u8>]) -> Result<(), String> {
    let found = files_of(mem, &dir.join(LOG_FOLDER));
    for at in [1, 2] {
        let name = segment(dir, FIRST_ADDED + at as u32).display().to_string();
        let aside = format!("{name}.damaged");
        ensure(
            found
                .iter()
                .any(|(n, data)| (*n == name || *n == aside) && *data == files[at]),
            || format!("the middle file {name} is not kept whole"),
        )?;
    }
    Ok(())
}

#[test]
fn a_stop_after_each_rename_of_a_four_file_repair_ends_the_same() {
    let _serial = crate::serial();
    let folder = Folder::new();
    let dir = folder.dir.path();
    let setup = SETUPS[0];
    for before in [Before::Healthy, Before::Emptied] {
        for chain in STOPPED_AFTER_EACH_RENAME {
            let when = format!("{before:?}, {chain:?}");
            let a = arranged(&folder, before, &chain, CUTS[1]);
            let mem = a.mem.after_process_crash();
            mem.set_quota(FULL);
            let images = Arc::new(Mutex::new(Vec::new()));
            let fs = Renaming {
                mem: mem.clone(),
                log: dir.join(LOG_FOLDER),
                images: images.clone(),
            };
            let result = start_on(setup_options(dir, Arc::new(fs), setup));
            assert!(result.is_err(), "{when}: the engine opened on a full disk");
            let images = std::mem::take(&mut *images.lock());
            assert_eq!(images.len(), 4, "{when}: two images for each rename");
            for (step, image) in images.iter().enumerate() {
                let when = format!("{when}, image {step}");
                middles_are_whole(dir, image, &a.files)
                    .unwrap_or_else(|reason| panic!("{when}: {reason}"));
                let mem = must_hold(dir, image, setup, ROOM, &a.docs, &when);
                middles_are_whole(dir, &mem, &a.files)
                    .unwrap_or_else(|reason| panic!("{when}: {reason}"));
                kept_whole(dir, &mem, &a.whole).unwrap_or_else(|reason| panic!("{when}: {reason}"));
                must_hold(dir, &mem, setup, ROOM, &a.docs, &when);
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Damage {
    Nothing,
    Torn,
    Zeros,
    Empty,
    Header,
    Headed,
    Lost,
}

const DAMAGES: [Damage; 7] = [
    Damage::Nothing,
    Damage::Torn,
    Damage::Zeros,
    Damage::Empty,
    Damage::Header,
    Damage::Headed,
    Damage::Lost,
];

#[derive(Debug)]
struct Cycled {
    before: Before,
    full_first: bool,
    setup: Setup,
    damages: [Damage; 3],
}

fn next_number(dir: &Path, mem: &MemFs) -> u32 {
    files_of(mem, &dir.join(LOG_FOLDER))
        .iter()
        .filter_map(|(name, _)| {
            let file = Path::new(name).file_name()?.to_str()?;
            file.split('.').next()?.parse::<u32>().ok()
        })
        .max()
        .map_or(1, |n| n + 1)
}

fn numbers_of(data: &[u8]) -> Vec<u64> {
    let mut found = Vec::new();
    let mut at = SEGMENT_HEADER;
    while at + BATCH_HEADER + 9 <= data.len() && data[at..at + 4] == *b"ELB1" {
        let mut length = [0; 4];
        length.copy_from_slice(&data[at + 4..at + 8]);
        let mut number = [0; 8];
        number.copy_from_slice(&data[at + BATCH_HEADER + 1..at + BATCH_HEADER + 9]);
        found.push(u64::from_le_bytes(number));
        at += BATCH_HEADER + u32::from_le_bytes(length) as usize;
    }
    found
}

fn last_number(dir: &Path, mem: &MemFs) -> u64 {
    files_of(mem, &dir.join(LOG_FOLDER))
        .iter()
        .filter(|(name, _)| name.ends_with(".seg"))
        .flat_map(|(_, data)| numbers_of(data))
        .max()
        .unwrap_or(0)
}

fn spoil_the_last_write(
    dir: &Path,
    mem: &MemFs,
    e: Opened,
    round: usize,
    damage: Damage,
) -> Result<(), String> {
    let log = dir.join(LOG_FOLDER);
    let sizes: BTreeMap<String, usize> = files_of(mem, &log)
        .into_iter()
        .map(|(name, data)| (name, data.len()))
        .collect();
    put(&e, &format!("cut{round}"), &long("cut"));
    flush(&e);
    drop(e);
    let grown: Vec<(String, usize)> = files_of(mem, &log)
        .into_iter()
        .filter(|(name, data)| {
            name.ends_with(".seg") && data.len() > *sizes.get(name).unwrap_or(&0)
        })
        .map(|(name, _)| {
            let old = sizes.get(&name).copied().unwrap_or(0).max(SEGMENT_HEADER);
            (name, old)
        })
        .collect();
    ensure(grown.len() == 1, || {
        format!("cycle {round}: the last write is in {grown:?}")
    })?;
    for (name, old) in grown {
        mem.mutate(Path::new(&name), |node| {
            if matches!(damage, Damage::Torn) {
                node.data.truncate(old + 20);
            } else {
                node.data[old..].fill(0);
            }
            node.synced = node.data.clone();
            node.shared = None;
        });
    }
    Ok(())
}

fn run_cycled(folder: &Folder, case: &Cycled) -> Result<(), String> {
    let dir = folder.dir.path();
    let prepared = folder.prepared(case.before);
    let mut mem = prepared.mem.after_process_crash();
    let mut docs = prepared.docs.clone();
    let mut full = case.full_first;
    for (round, &damage) in case.damages.iter().enumerate() {
        let (next, result, _) = attempt(dir, &mem, case.setup, quota_of(full));
        mem = next;
        let e = result.map_err(|err| format!("cycle {round}: refused: {err}"))?;
        same(&e, &docs, &format!("cycle {round}"))?;
        let mut written = Vec::new();
        confirmed(&e, &format!("c{round}"), &mut written);
        docs.extend(written);
        if matches!(damage, Damage::Torn | Damage::Zeros) {
            spoil_the_last_write(dir, &mem, e, round, damage)?;
        } else {
            drop(e);
            let id = next_number(dir, &mem);
            let state = match damage {
                Damage::Empty => Some(V),
                Damage::Header => Some(H),
                Damage::Headed => Some(Z),
                Damage::Lost => Some(L),
                _ => None,
            };
            if let Some(state) = state {
                let lots = folder.lots(0, last_number(dir, &mem) + 1);
                let file = laid(state, id, &lots, CUTS[1]);
                add_segment(dir, &mem, id, &file.data);
            }
        }
        mem = cut_off(&mem, case.setup.0);
        full = !full;
    }
    let (mem, result, _) = attempt(dir, &mem, case.setup, ROOM);
    let e = result.map_err(|err| format!("after the cycles: refused: {err}"))?;
    same(&e, &docs, "after the cycles")?;
    drop(e);
    if case.before == Before::Healthy {
        return Ok(());
    }
    kept_whole(dir, &mem, &prepared.whole)
}

#[test]
fn a_fixed_part_of_the_three_cycles_keeps_every_confirmed_write() {
    let mut found = Vec::new();
    for before in [Before::Healthy, Before::Emptied] {
        for full_first in [false, true] {
            for at in 0..DAMAGES.len() {
                found.push(Cycled {
                    before,
                    full_first,
                    setup: SETUPS[found.len() % SETUPS.len()],
                    damages: [0, 1, 2].map(|step| DAMAGES[(at + step) % DAMAGES.len()]),
                });
            }
        }
    }
    assert_eq!(found.len(), 28);
    swept(&found, run_cycled);
}

#[test]
#[ignore = "too long for every run: run once before a merge"]
fn three_cycles_of_start_write_and_cut_keep_every_confirmed_write() {
    let mut found = Vec::new();
    for before in [Before::Healthy, Before::Emptied] {
        for full_first in [false, true] {
            for first in DAMAGES {
                for second in DAMAGES {
                    for third in DAMAGES {
                        found.push(Cycled {
                            before,
                            full_first,
                            setup: SETUPS[found.len() % SETUPS.len()],
                            damages: [first, second, third],
                        });
                    }
                }
            }
        }
    }
    assert_eq!(found.len(), 1372);
    swept(&found, run_cycled);
}

fn must_refuse(dir: &Path, mem: &MemFs, setup: Setup, quota: i64, when: &str) -> String {
    let before = files_of(mem, dir);
    let (after, result, _) = attempt(dir, mem, setup, quota);
    let Err(err) = result else {
        panic!("{when}: the engine opened");
    };
    if quota == ROOM {
        let (code, text) = check_of(dir, mem);
        assert!(
            code != cmd::EXIT_DONE,
            "{when}: the start refuses, the check says all is well: {text}"
        );
    }
    unchanged(&before, &files_of(&after, dir)).unwrap_or_else(|reason| panic!("{when}: {reason}"));
    err
}

fn must_hold(
    dir: &Path,
    mem: &MemFs,
    setup: Setup,
    quota: i64,
    wanted: &Docs,
    when: &str,
) -> MemFs {
    let (after, result, _) = attempt(dir, mem, setup, quota);
    let e = result.unwrap_or_else(|err| panic!("{when}: refused: {err}"));
    same(&e, wanted, when).unwrap_or_else(|reason| panic!("{reason}"));
    after
}

fn put_file(mem: &MemFs, path: &Path, data: &[u8]) {
    let f = mem
        .open_file(path, OpenFlags::RDWR | OpenFlags::CREATE, 0o600)
        .unwrap_or_else(|err| panic!("cannot create {path:?}: {err}"));
    let (_, failed) = f.write_at(data, 0);
    assert!(failed.is_none(), "cannot fill {path:?}");
    f.sync().unwrap_or_else(|err| panic!("{err}"));
    let parent = path
        .parent()
        .unwrap_or_else(|| panic!("no parent: {path:?}"));
    mem.sync_dir(parent).unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn a_file_without_a_body_that_the_checkpoint_uses_is_refused_with_and_without_room() {
    let _serial = crate::serial();
    let donor = donated();
    for state in [V, P, O] {
        for follower in [None, Some(C), Some(Z)] {
            let dir = TempDir::new();
            let e = open(dir.path());
            put(&e, "a", "first");
            checkpoint(&e);
            e.abandon();
            point_at(dir.path(), 1, SEGMENT_HEADER);
            write(&segment(dir.path(), 1), &laid(state, 1, &[], 0).data);
            let mem = loaded(dir.path());
            if let Some(follower) = follower {
                let first = manifest(dir.path()).lsn + 1 + LSN_JUMP;
                let lots = numbered_from(&donor[..LOTS], first);
                add_segment(dir.path(), &mem, 2, &laid(follower, 2, &lots, CUTS[1]).data);
            }
            for setup in SETUPS {
                for quota in [ROOM, FULL, FULL, FULL] {
                    let when = format!("{state:?}, {follower:?}, {setup:?}, quota {quota}");
                    must_refuse(dir.path(), &mem.after_process_crash(), setup, quota, &when);
                }
            }
        }
    }
}

#[test]
fn a_young_folder_without_a_manifest_starts_beside_an_older_checkpoint_name() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(dir.path());
    let mut written = 0;
    while !listed(dir.path()).contains(&2) {
        put(&e, &format!("k{written}"), &long("kept"));
        written += 1;
    }
    for i in 0..3 {
        put(&e, &format!("u{i}"), &long("unconfirmed"));
    }
    flush(&e);
    e.abandon();
    assert!(!dir.path().join(MANIFEST_FILE).exists());
    let last = batches(dir.path(), 1)
        .last()
        .map(|b| b.lsn)
        .unwrap_or_else(|| panic!("no batch before N"));
    let kept = written + 3 - batches(dir.path(), 2).len();
    lose_the_start(&segment(dir.path(), 2));
    let docs: Docs = (0..kept).map(|i| (format!("k{i}"), long("kept"))).collect();
    for name in [last, last - 1] {
        let path = dir.path().join(format!("kv-{name:016}.ckpt"));
        write(&path, &[]);
        let mem = loaded(dir.path());
        for setup in SETUPS {
            for quota in [ROOM, FULL] {
                let when = format!("kv {name}, {setup:?}, quota {quota}");
                must_hold(dir.path(), &mem, setup, quota, &docs, &when);
            }
        }
        std::fs::remove_file(&path).unwrap_or_else(|err| panic!("{err}"));
    }
}

fn without_manifest(dir: &Path, removed: bool) -> MemFs {
    let mem = loaded(dir);
    let path = dir.join(MANIFEST_FILE);
    if removed {
        mem.remove(&path).unwrap_or_else(|err| panic!("{err}"));
        mem.sync_dir(dir).unwrap_or_else(|err| panic!("{err}"));
    } else {
        mem.mutate(&path, |node| {
            node.data = b"unreadable".to_vec();
            node.synced = node.data.clone();
            node.shared = None;
        });
    }
    mem
}

#[test]
fn the_previous_manifest_starts_on_a_whole_log() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(dir.path());
    put(&e, "a", "first");
    checkpoint(&e);
    put(&e, "b", "first");
    checkpoint(&e);
    e.abandon();
    let docs: Docs = ["a", "b"]
        .into_iter()
        .map(|id| (id.to_string(), "first".to_string()))
        .collect();
    for removed in [false, true] {
        for setup in SETUPS {
            for quota in [ROOM, FULL] {
                let when = format!("removed {removed}, {setup:?}, quota {quota}");
                let mem = without_manifest(dir.path(), removed);
                must_hold(dir.path(), &mem, setup, quota, &docs, &when);
            }
        }
    }
}

#[test]
fn the_previous_manifest_refuses_an_emptied_file_before_the_last_checkpoint() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(dir.path());
    put(&e, "a", "first");
    checkpoint(&e);
    let mut written = 0;
    while !listed(dir.path()).contains(&2) {
        put(&e, &format!("k{written}"), &long("kept"));
        written += 1;
    }
    for i in 0..3 {
        put(&e, &format!("u{i}"), &long("unconfirmed"));
    }
    checkpoint(&e);
    e.abandon();
    lose_the_start(&segment(dir.path(), 2));
    for removed in [false, true] {
        for setup in SETUPS {
            for quota in [ROOM, FULL] {
                let when = format!("removed {removed}, {setup:?}, quota {quota}");
                let mem = without_manifest(dir.path(), removed);
                let err = must_refuse(dir.path(), &mem, setup, quota, &when);
                assert!(err.contains(INCOMPLETE), "{when}: {err}");
            }
        }
    }
}

#[test]
fn room_for_a_header_only_starts_and_reports_the_checkpoint() {
    let _serial = crate::serial();
    let folder = Folder::new();
    let dir = folder.dir.path();
    let docs = &folder.emptied.docs;
    for setup in SETUPS {
        let mem = folder.emptied.mem.after_process_crash();
        mem.set_quota(SEGMENT_HEADER as i64);
        let failed = Arc::new(AtomicUsize::new(0));
        let seen = failed.clone();
        let opts = Options {
            on_checkpoint: Some(Arc::new(move |err: Option<&BoxError>| {
                if err.is_some() {
                    seen.fetch_add(1, Ordering::SeqCst);
                }
            })),
            ..setup_options(dir, Arc::new(mem.clone()), setup)
        };
        let e = start_on(opts).unwrap_or_else(|err| panic!("{setup:?}: refused: {err}"));
        mem.set_quota(ROOM);
        assert_eq!(failed.load(Ordering::SeqCst), 1, "{setup:?}");
        same(&e, docs, "room for a header").unwrap_or_else(|reason| panic!("{reason}"));
        drop(e);
        must_hold(
            dir,
            &mem,
            setup,
            ROOM,
            docs,
            &format!("{setup:?}: with room"),
        );
    }
}

#[test]
fn no_room_for_16_bytes_refuses_three_times_and_loses_nothing() {
    let _serial = crate::serial();
    let folder = Folder::new();
    let dir = folder.dir.path();
    for before in [Before::Healthy, Before::Emptied] {
        for chain in NO_ROOM_FOR_16_BYTES {
            let a = arranged(&folder, before, &chain, CUTS[1]);
            for setup in SETUPS {
                let when = format!("{before:?}, {chain:?}, {setup:?}");
                let mut mem = a.mem.after_process_crash();
                let original = files_of(&mem, dir);
                for round in 1..=3 {
                    let (next, result, _) = attempt(dir, &mem, setup, FULL);
                    assert!(result.is_err(), "{when}: start {round} opens");
                    unchanged(&original, &files_of(&next, dir))
                        .unwrap_or_else(|reason| panic!("{when}: {reason}"));
                    mem = next;
                }
                let mem = must_hold(dir, &mem, setup, ROOM, &a.docs, &when);
                kept_whole(dir, &mem, &a.whole).unwrap_or_else(|reason| panic!("{reason}"));
            }
        }
    }
}

#[test]
fn an_empty_file_before_a_cut_one_needs_room_for_two_headers() {
    let _serial = crate::serial();
    let folder = Folder::new();
    let dir = folder.dir.path();
    for before in [Before::Healthy, Before::Emptied] {
        for chain in [[V, Z], [V, C], [P, Z], [P, C]] {
            let a = arranged(&folder, before, &chain, CUTS[1]);
            for setup in SETUPS {
                let when = format!("{before:?}, {chain:?}, {setup:?}");
                let (mem, result, _) = attempt(dir, &a.mem, setup, SEGMENT_HEADER as i64);
                assert!(result.is_err(), "{when}: opens with 16 bytes");
                kept_whole(dir, &mem, &a.whole).unwrap_or_else(|reason| panic!("{reason}"));
                let mem = must_hold(dir, &mem, setup, ROOM, &a.docs, &when);
                kept_whole(dir, &mem, &a.whole).unwrap_or_else(|reason| panic!("{reason}"));

                let quota = 2 * SEGMENT_HEADER as i64;
                must_hold(dir, &a.mem, setup, quota, &a.docs, &when);
            }
        }
    }
}

struct NoRename {
    mem: MemFs,
    id: u32,
}

impl Fs for NoRename {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        self.mem.open_file(path, flags, mode)
    }

    fn remove(&self, path: &Path) -> Result<(), FsError> {
        self.mem.remove(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        if from.ends_with(journal::segment_name(self.id)) {
            return Err(FsError::errno(libc::ENOSPC));
        }
        self.mem.rename(from, to)
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<DirEntry>, FsError> {
        self.mem.read_dir(path)
    }

    fn mkdir_all(&self, path: &Path, mode: u32) -> Result<(), FsError> {
        self.mem.mkdir_all(path, mode)
    }

    fn sync_dir(&self, path: &Path) -> Result<(), FsError> {
        self.mem.sync_dir(path)
    }
}

#[test]
fn a_refused_rename_of_the_emptied_file_does_not_refuse_the_start() {
    let _serial = crate::serial();
    let folder = Folder::new();
    let dir = folder.dir.path();
    let docs = &folder.emptied.docs;
    for setup in SETUPS {
        let mem = folder.emptied.mem.after_process_crash();
        let fs = NoRename {
            mem: mem.clone(),
            id: 2,
        };
        let e = start_on(setup_options(dir, Arc::new(fs), setup))
            .unwrap_or_else(|err| panic!("{setup:?}: refused: {err}"));
        same(&e, docs, "rename of N refused").unwrap_or_else(|reason| panic!("{reason}"));
        drop(e);
        kept_whole(dir, &mem, &folder.emptied.whole).unwrap_or_else(|reason| panic!("{reason}"));
        must_hold(dir, &mem, setup, ROOM, docs, &format!("{setup:?}: again"));
    }
}

#[test]
fn a_refused_rename_of_a_later_file_refuses_without_a_loss() {
    let _serial = crate::serial();
    let folder = Folder::new();
    let dir = folder.dir.path();
    let behind: [(Before, &[State], u32); 2] =
        [(Before::Emptied, &[X], 3), (Before::Healthy, &[K, X], 4)];
    for (before, chain, id) in behind {
        let a = arranged(&folder, before, chain, CUTS[1]);
        for setup in SETUPS {
            let when = format!("{before:?}, {chain:?}, {setup:?}");
            let mem = a.mem.after_process_crash();
            let original = files_of(&mem, dir);
            let fs = NoRename {
                mem: mem.clone(),
                id,
            };
            let Err(err) = start_on(setup_options(dir, Arc::new(fs), setup)) else {
                panic!("{when}: the engine opened");
            };
            if before == Before::Emptied {
                assert_eq!(err, FULL_DISK, "{when}");
            }
            let fresh = header_of(FIRST_ADDED + chain.len() as u32);
            unchanged_but(&original, &files_of(&mem, dir), &fresh)
                .unwrap_or_else(|reason| panic!("{when}: {reason}"));
            let mem = must_hold(dir, &mem, setup, ROOM, &a.docs, &when);
            kept_whole(dir, &mem, &a.whole).unwrap_or_else(|reason| panic!("{reason}"));
        }
    }
}

#[test]
fn older_copies_behind_an_emptied_file_are_left_and_their_numbers_not_reused() {
    let _serial = crate::serial();
    let folder = Folder::new();
    let dir = folder.dir.path();
    let a = arranged(&folder, Before::Emptied, &[X], CUTS[1]);
    let older = [
        "000002.seg.damaged",
        "000003.seg.damaged",
        "000009.seg.damaged",
    ];
    let log = dir.join(LOG_FOLDER);
    for setup in SETUPS {
        let when = format!("{setup:?}");
        let mem = a.mem.after_process_crash();
        for name in older {
            put_file(&mem, &log.join(name), name.as_bytes());
        }
        let mem = must_hold(dir, &mem, setup, ROOM, &a.docs, &when);
        let mem = must_hold(dir, &mem, setup, ROOM, &a.docs, &when);
        let files = files_of(&mem, &log);
        for name in older {
            let path = log.join(name).display().to_string();
            assert!(
                files
                    .iter()
                    .any(|(n, data)| *n == path && data == name.as_bytes()),
                "{when}: {name}"
            );
        }
        let numbers: Vec<u32> = files
            .iter()
            .filter(|(n, _)| n.ends_with(".seg"))
            .filter_map(|(n, _)| Path::new(n).file_stem()?.to_str()?.parse().ok())
            .collect();
        assert!(numbers.iter().any(|&n| n > 9), "{when}: {numbers:?}");
        assert!(
            numbers.iter().all(|&n| n == 1 || n > 9),
            "{when}: {numbers:?}"
        );
        kept_whole(dir, &mem, &a.whole).unwrap_or_else(|reason| panic!("{reason}"));
    }
}

#[test]
fn a_header_left_by_an_earlier_stop_keeps_its_number() {
    let _serial = crate::serial();
    let folder = Folder::new();
    let dir = folder.dir.path();
    let a = arranged(&folder, Before::Emptied, &[H], CUTS[1]);
    for setup in SETUPS {
        for quota in [ROOM, FULL] {
            let when = format!("{setup:?}, quota {quota}");
            let mem = must_hold(dir, &a.mem, setup, quota, &a.docs, &when);
            let names: Vec<String> = mem.list(&dir.join(LOG_FOLDER));
            assert!(
                !names.iter().any(|n| n.ends_with("000004.seg")),
                "{when}: {names:?}"
            );
        }
    }
}

#[test]
fn a_removed_file_that_comes_back_is_ignored() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let value = long("value");
    let e = open(dir.path());
    let set = || {
        e.kv_put(b"key", value.as_bytes(), 0)
            .unwrap_or_else(|err| panic!("the write of the key failed: {err}"));
    };
    while !listed(dir.path()).contains(&3) {
        set();
    }
    set();
    flush(&e);
    let dead: Vec<(u32, Vec<u8>)> = [1, 2]
        .into_iter()
        .map(|id| (id, read(&segment(dir.path(), id))))
        .collect();
    checkpoint(&e);
    e.abandon();
    assert!(!listed(dir.path()).contains(&1), "{:?}", listed(dir.path()));
    for (id, data) in &dead {
        write(&segment(dir.path(), *id), data);
    }
    for round in 0..2 {
        let e = open(dir.path());
        let found = e.kv_get(b"key").and_then(|(value, _)| value.ok().flatten());
        assert_eq!(found.as_deref(), Some(value.as_bytes()), "{round}");
        e.abandon();
    }
}
