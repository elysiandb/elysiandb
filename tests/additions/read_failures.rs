use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use elysiandb::acl::{self, Permission};
use elysiandb::api;
use elysiandb::ariane::LOG_FOLDER;
use elysiandb::boot;
use elysiandb::cache;
use elysiandb::configuration::Config;
use elysiandb::durable::{DirEntry, File, Fs, FsError, OpenFlags, OsFs};
use elysiandb::gocompat::json::{self, Value};
use elysiandb::gocompat::time::Duration as GoDuration;
use elysiandb::hook::{self, Hook};
use elysiandb::httpd::{Handler, Request, RequestCtx};
use elysiandb::security::{self, BasicUser, Role};
use elysiandb::storage;

use crate::hook::{Setup, obj, s, setup_with, write};

const MARK: &[u8] = b"UNREADABLE-MARK";
const FAILURE: &str = "Error processing request";
const SOON: Duration = Duration::from_secs(5);
const PAST_RETRY: Duration = Duration::from_secs(33);

const TOTAL_SCRIPT: &str = r#"function postRead(ctx) {
  var rows = ctx.query("purchase", {})
  var total = 0
  for (var i = 0; i < rows.length; i++) {
    var p = rows[i]
    total += p.price || 0
  }
  ctx.entity.spent = total
}"#;

#[derive(Default)]
struct Switch {
    held: AtomicBool,
    failing: AtomicBool,
    hits: AtomicUsize,
}

impl Switch {
    fn fail(&self, on: bool) {
        self.failing.store(on, Ordering::SeqCst);
    }

    fn hold(&self, on: bool) {
        self.held.store(on, Ordering::SeqCst);
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    fn stops(&self, read: &[u8]) -> bool {
        let armed = self.held.load(Ordering::SeqCst) || self.failing.load(Ordering::SeqCst);
        if !armed || !read.windows(MARK.len()).any(|w| w == MARK) {
            return false;
        }
        self.hits.fetch_add(1, Ordering::SeqCst);
        while self.held.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(5));
        }

        self.failing.load(Ordering::SeqCst)
    }
}

struct MarkedFs {
    inner: OsFs,
    switch: Arc<Switch>,
}

impl Fs for MarkedFs {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        let file = self.inner.open_file(path, flags, mode)?;
        let watched = path.components().any(|c| c.as_os_str() == LOG_FOLDER);

        Ok(Arc::new(MarkedFile {
            file,
            watched,
            switch: self.switch.clone(),
        }))
    }

    fn remove(&self, path: &Path) -> Result<(), FsError> {
        self.inner.remove(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        self.inner.rename(from, to)
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<DirEntry>, FsError> {
        self.inner.read_dir(path)
    }

    fn mkdir_all(&self, path: &Path, mode: u32) -> Result<(), FsError> {
        self.inner.mkdir_all(path, mode)
    }

    fn sync_dir(&self, path: &Path) -> Result<(), FsError> {
        self.inner.sync_dir(path)
    }
}

struct MarkedFile {
    file: Arc<dyn File>,
    watched: bool,
    switch: Arc<Switch>,
}

impl File for MarkedFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        let (n, err) = self.file.read_at(buf, off);
        if self.watched && self.switch.stops(&buf[..n]) {
            return (0, Some(FsError::errno(libc::EIO)));
        }

        (n, err)
    }

    fn write_at(&self, buf: &[u8], off: u64) -> (usize, Option<FsError>) {
        self.file.write_at(buf, off)
    }

    fn sync(&self) -> Result<(), FsError> {
        self.file.sync()
    }

    fn truncate(&self, size: u64) -> Result<(), FsError> {
        self.file.truncate(size)
    }

    fn close(&self) -> Result<(), FsError> {
        self.file.close()
    }

    fn size(&self) -> Result<u64, FsError> {
        self.file.size()
    }
}

struct Faulty {
    switch: Arc<Switch>,
    before: storage::Hooks,
}

impl Drop for Faulty {
    fn drop(&mut self) {
        self.switch.fail(false);
        self.switch.hold(false);
        let _ = storage::close();
        storage::set_hooks(self.before.clone());
    }
}

fn open() {
    let _ = storage::close();
    storage::load_db();
    storage::load_json_db();
}

fn reopen() {
    let e = storage::engine().expect("the storage engine is not open");
    e.checkpoint()
        .unwrap_or_else(|err| panic!("the checkpoint failed: {err}"));
    open();
}

fn reopen_as_server() {
    reopen();
    storage::close().expect("the storage engine does not close");
    storage::open(storage::MODE_SERVER).expect("the storage engine does not open");
    storage::load_json_db();
}

fn faulty_store(cached: bool) -> (Setup, Faulty) {
    faulty_store_with(cached, |_| {})
}

fn faulty_store_with(cached: bool, configure: fn(&mut Config)) -> (Setup, Faulty) {
    let setup = setup_with(|cfg| {
        cfg.store.durability = "write".to_string();
        cfg.api.cache.enabled = cached;
        configure(cfg);
    });
    api::index::register();
    cache::init_cache(GoDuration(30 * GoDuration::SECOND.0));

    let switch = Arc::new(Switch::default());
    let before = storage::hooks();
    let mut hooks = before.clone();
    hooks.fs = Some(Arc::new(MarkedFs {
        inner: OsFs,
        switch: switch.clone(),
    }));
    hooks.value_cache_bytes = Some(Arc::new(|_: &Config| 1));
    let _ = storage::close();
    storage::set_hooks(hooks);
    let faulty = Faulty { switch, before };
    open();
    hook::init_hooks();

    (setup, faulty)
}

fn post_read_hook(entity: &str, script: &str) {
    hook_on(entity, "post_read", script);
}

fn hook_on(entity: &str, event: &str, script: &str) {
    let mut h = Hook {
        name: format!("on {entity}"),
        script: script.to_string(),
        entity: entity.to_string(),
        event: event.to_string(),
        language: "javascript".to_string(),
        enabled: true,
        ..Hook::default()
    };
    hook::create_hook(&mut h).unwrap_or_else(|err| panic!("the hook was not created: {err:?}"));
}

struct Answer {
    status: u16,
    cache: String,
    kind: String,
    body: String,
}

fn call(method: &str, path: &str, body: &str) -> Answer {
    send(
        &boot::new_http_handler(boot::new_router()),
        method,
        path,
        body,
    )
}

fn send(h: &Handler, method: &str, path: &str, body: &str) -> Answer {
    let mut req = Request::new();
    req.header.set_method(method);
    req.set_request_uri(path);
    if !body.is_empty() {
        req.header.set_content_type("application/json");
        req.set_body(body.as_bytes());
    }
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    h(&mut ctx);

    Answer {
        status: ctx.response.status_code(),
        cache: String::from_utf8_lossy(ctx.response.header.peek("X-Elysian-Cache")).into_owned(),
        kind: String::from_utf8_lossy(ctx.response.header.content_type()).into_owned(),
        body: String::from_utf8_lossy(ctx.response.body()).into_owned(),
    }
}

fn refused(answer: &Answer, what: &str) {
    assert_eq!(answer.status, 500, "{what}: {}", answer.body);
    assert_eq!(answer.body, FAILURE, "{what}");
    assert_eq!(answer.cache, "MISS", "{what}");
    assert_eq!(answer.kind, "text/plain; charset=utf-8", "{what}");
}

type Call = (&'static str, &'static str, &'static str);

fn refused_until_readable(data: fn(), warm: &[Call], calls: &[Call]) {
    for cached in [false, true] {
        for &(method, path, body) in calls {
            let (_setup, faulty) = faulty_store(cached);
            data();
            reopen();
            for &(method, path, body) in warm {
                let answer = call(method, path, body);
                assert_eq!(answer.status, 200, "{path}: {}", answer.body);
            }

            faulty.switch.fail(true);
            refused(&call(method, path, body), path);
            refused(&call(method, path, body), path);
            assert!(faulty.switch.hits() > 0, "{path}: nothing was read");

            faulty.switch.fail(false);
            let healthy = call(method, path, body);
            assert_eq!(healthy.status, 200, "{path}: {}", healthy.body);
        }
    }
}

fn get(path: &'static str) -> Call {
    ("GET", path, "")
}

fn query(body: &'static str) -> Call {
    ("POST", "/api/query", body)
}

fn note(id: &str, title: &str, rank: f64, mark: &str) {
    write(
        "note",
        obj(vec![
            ("id", s(id)),
            ("title", s(title)),
            ("rank", Value::Number(rank)),
            ("mark", s(mark)),
        ]),
    );
}

fn notes() {
    note("n1", "alpha", 1.0, "");
    note("n2", "beta", 1.0, "UNREADABLE-MARK");
    note("n3", "gamma", 2.0, "");
}

fn link(id: &str) -> Value {
    Value::Object(obj(vec![("@entity", s("author")), ("id", s(id))]))
}

fn posts() {
    write(
        "author",
        obj(vec![("id", s("a1")), ("name", s("UNREADABLE-MARK"))]),
    );
    write(
        "post",
        obj(vec![
            ("id", s("p1")),
            ("title", s("one")),
            ("author", link("a1")),
        ]),
    );
}

fn post_without_author() {
    posts();
    write(
        "post",
        obj(vec![
            ("id", s("p2")),
            ("title", s("two")),
            ("author", link("gone")),
        ]),
    );
}

#[test]
fn a_checked_filter_reads_every_candidate() {
    refused_until_readable(
        notes,
        &[],
        &[
            get("/api/note?search=unreadable"),
            get("/api/note?filter[title][lt]=zzzz"),
            query(r#"{"entity":"note","filters":{"and":[{"title":{"lt":"zzzz"}}]}}"#),
        ],
    );
}

#[test]
fn a_page_ignores_what_it_does_not_read() {
    let (_setup, faulty) = faulty_store(false);
    notes();
    reopen();
    let warm = call("GET", "/api/note?filter[title]=alpha&limit=7", "");
    assert_eq!(warm.status, 200, "{}", warm.body);

    faulty.switch.fail(true);
    for path in ["/api/note?limit=1", "/api/note?filter[title]=alpha"] {
        let answer = call("GET", path, "");
        assert_eq!(answer.status, 200, "{path}: {}", answer.body);
        assert!(answer.body.contains("alpha"), "{path}: {}", answer.body);
    }
    assert_eq!(faulty.switch.hits(), 0);
}

#[test]
fn a_sort_reads_every_row() {
    refused_until_readable(
        notes,
        &[],
        &[
            get("/api/note?sort[title]=asc"),
            query(r#"{"entity":"note","sorts":{"title":"desc"}}"#),
        ],
    );
}

#[test]
fn a_sort_on_two_fields_reads_ties() {
    refused_until_readable(
        notes,
        &[query(
            r#"{"entity":"note","sorts":{"rank":"asc"},"limit":7}"#,
        )],
        &[query(
            r#"{"entity":"note","sorts":{"rank":"asc","title":"asc"},"sortOrder":["rank","title"]}"#,
        )],
    );
}

#[test]
fn chosen_fields_read_the_whole_page() {
    refused_until_readable(
        notes,
        &[],
        &[get("/api/note?fields=title"), get("/api/note?includes=all")],
    );
}

#[test]
fn a_document_that_cannot_be_decoded_is_refused() {
    let (_setup, _faulty) = faulty_store(false);
    notes();
    let engine = storage::engine().expect("the storage engine is not open");
    engine
        .update(|tx| {
            tx.put_bytes(
                b"note",
                b"n2",
                b"{broken".to_vec(),
                Some(obj(vec![("id", s("n2"))])),
            )
        })
        .unwrap_or_else(|err| panic!("cannot damage the note: {err}"));

    for path in [
        "/api/note?search=alpha",
        "/api/note?filter[title][lt]=zzzz",
        "/api/note?sort[rank]=asc&sort[title]=asc",
        "/api/note?fields=title",
        "/api/note?countOnly=true&filter[title][lt]=zzzz",
    ] {
        refused(&call("GET", path, ""), path);
    }
}

#[test]
fn a_link_is_read_or_refused() {
    refused_until_readable(posts, &[], &[get("/api/post?includes=author")]);
}

#[test]
fn a_link_to_nothing_is_left_as_is() {
    let (_setup, faulty) = faulty_store(false);
    post_without_author();
    reopen();

    let answer = call("GET", "/api/post?filter[title]=two&includes=author", "");
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert!(answer.body.contains(r#""id":"gone""#), "{}", answer.body);
    assert_eq!(faulty.switch.hits(), 0);
}

#[test]
fn a_filter_through_a_link_reads_it() {
    refused_until_readable(
        posts,
        &[],
        &[
            get("/api/post?filter[author.name]=nobody"),
            get("/api/post?search=nobody&includes=author"),
            get("/api/post?sort[author.name]=asc&includes=author"),
            get("/api/post?countOnly=true&sort[author.name]=asc&includes=author"),
        ],
    );
}

fn store_null(entity: &str, id: &str) {
    let engine = storage::engine().expect("the storage engine is not open");
    engine
        .update(|tx| tx.put_bytes(entity.as_bytes(), id.as_bytes(), b"null".to_vec(), None))
        .unwrap_or_else(|err| panic!("cannot store null: {err}"));
}

#[test]
fn a_stored_null_is_left_out_of_what_is_decoded() {
    let (_setup, _faulty) = faulty_store(false);
    notes();
    posts();
    store_null("note", "n2");
    store_null("author", "a1");

    for path in [
        "/api/note?search=a",
        "/api/note?filter[title][lt]=zzzz",
        "/api/note?sort[title]=asc",
        "/api/note?sort[rank]=asc&sort[title]=asc",
        "/api/note?fields=title",
    ] {
        let answer = call("GET", path, "");
        assert_eq!(answer.status, 200, "{path}: {}", answer.body);
        assert!(answer.body.contains("gamma"), "{path}: {}", answer.body);
        assert!(!answer.body.contains("null"), "{path}: {}", answer.body);
    }

    let count = call("GET", "/api/note?countOnly=true&filter[title][lt]=zzzz", "");
    assert_eq!(count.body, r#"{"count":2}"#);

    for path in [
        "/api/post?includes=author",
        "/api/post?filter[author.name]=nobody",
        "/api/post?sort[author.name]=asc&includes=author",
    ] {
        let answer = call("GET", path, "");
        assert_eq!(answer.status, 200, "{path}: {}", answer.body);
    }
}

#[test]
fn a_checked_count_reads_its_documents() {
    refused_until_readable(
        notes,
        &[],
        &[
            get("/api/note?countOnly=true&search=unreadable"),
            get("/api/note?countOnly=true&filter[title][lt]=zzzz"),
            query(
                r#"{"entity":"note","countOnly":true,"filters":{"and":[{"title":{"lt":"zzzz"}}]}}"#,
            ),
        ],
    );
}

const KEEP_ALL: &str = r#"function preRead(ctx) {
  ctx.entity.kept = "yes"
}"#;

#[test]
fn a_plain_page_answers_an_error() {
    refused_until_readable(
        notes,
        &[],
        &[
            get("/api/note"),
            query(r#"{"entity":"note"}"#),
            get("/api/note?limit=2"),
        ],
    );
}

#[test]
fn an_indexed_filter_reads_its_page() {
    refused_until_readable(
        notes,
        &[get("/api/note?filter[title]=beta&limit=7")],
        &[
            get("/api/note?filter[title]=beta"),
            query(r#"{"entity":"note","filters":{"and":[{"title":{"eq":"beta"}}]}}"#),
        ],
    );
}

#[test]
fn a_plain_count_reads_nothing() {
    let (_setup, faulty) = faulty_store(false);
    notes();
    reopen();

    faulty.switch.fail(true);
    for path in ["/api/note?countOnly=true", "/api/note/count"] {
        let answer = call("GET", path, "");
        assert_eq!(answer.status, 200, "{path}: {}", answer.body);
        assert_eq!(answer.body, r#"{"count":3}"#, "{path}");
    }
    assert_eq!(faulty.switch.hits(), 0);
}

#[test]
fn one_document_is_read_or_refused() {
    refused_until_readable(notes, &[], &[get("/api/note/n2")]);
}

#[test]
fn its_links_are_read_too() {
    refused_until_readable(posts, &[], &[get("/api/post/p1?includes=author")]);
}

fn large_notes() {
    let filler = "x".repeat(8 << 10);
    for n in 0..1200 {
        let mark = if n == 1190 { "UNREADABLE-MARK" } else { "" };
        note(&format!("n{n:05}"), &filler, f64::from(n), mark);
    }
}

#[test]
fn a_large_page_fails_before_its_first_byte() {
    let (_setup, faulty) = faulty_store(false);
    large_notes();
    reopen();

    faulty.switch.fail(true);
    for (method, path, body) in [
        get("/api/note"),
        query(r#"{"entity":"note"}"#),
        get("/api/note?fields=title"),
    ] {
        refused(&call(method, path, body), path);
    }
}

#[test]
fn a_failed_answer_is_not_kept() {
    let (_setup, faulty) = faulty_store(true);
    notes();
    reopen();

    for (method, path, body, complete) in [
        ("GET", "/api/note", "", "beta"),
        ("POST", "/api/query", r#"{"entity":"note"}"#, "beta"),
        ("GET", "/api/note/n2", "", "beta"),
        (
            "GET",
            "/api/note?countOnly=true&search=a",
            "",
            r#"{"count":3}"#,
        ),
    ] {
        faulty.switch.fail(true);
        refused(&call(method, path, body), path);
        faulty.switch.fail(false);
        let answer = call(method, path, body);
        assert_eq!(answer.status, 200, "{path}: {}", answer.body);
        assert_ne!(answer.cache, "HIT", "{path}");
        assert!(answer.body.contains(complete), "{path}: {}", answer.body);
    }
}

#[test]
fn a_kept_page_is_still_served() {
    let (_setup, faulty) = faulty_store(true);
    notes();
    reopen();

    let calls = [
        get("/api/note"),
        query(r#"{"entity":"note"}"#),
        get("/api/note/n2"),
    ];
    for (method, path, body) in calls {
        assert_eq!(call(method, path, body).status, 200, "{path}");
    }

    faulty.switch.fail(true);
    for (method, path, body) in calls {
        let answer = call(method, path, body);
        assert_eq!(answer.status, 200, "{path}: {}", answer.body);
        assert_eq!(answer.cache, "HIT", "{path}");
    }
}

#[test]
fn a_filter_after_hooks_reads_its_rows() {
    for (data, hooked, calls) in [
        (
            notes as fn(),
            "note",
            [
                get("/api/note?filter[title][lt]=zzzz"),
                query(r#"{"entity":"note","filters":{"and":[{"title":{"lt":"zzzz"}}]}}"#),
            ],
        ),
        (
            posts as fn(),
            "post",
            [
                get("/api/post?filter[author.name]=nobody"),
                get("/api/post?filter[title]=one&includes=author"),
            ],
        ),
    ] {
        let (_setup, faulty) = faulty_store(false);
        data();
        hook_on(hooked, "pre_read", KEEP_ALL);
        reopen();

        faulty.switch.fail(true);
        for (method, path, body) in calls {
            refused(&call(method, path, body), path);
        }
        faulty.switch.fail(false);
        for (method, path, body) in calls {
            let answer = call(method, path, body);
            assert_eq!(answer.status, 200, "{path}: {}", answer.body);
        }
    }
}

#[test]
fn a_stored_null_keeps_its_place_in_a_plain_list() {
    let (_setup, _faulty) = faulty_store(false);
    notes();
    store_null("note", "n2");

    let answer = call("GET", "/api/note/n2", "");
    assert_eq!(answer.status, 404, "{}", answer.body);
    for (method, path, body) in [get("/api/note"), query(r#"{"entity":"note"}"#)] {
        let answer = call(method, path, body);
        assert_eq!(answer.status, 200, "{path}: {}", answer.body);
        assert!(answer.body.contains("gamma"), "{path}: {}", answer.body);
        assert!(answer.body.contains(",null,"), "{path}: {}", answer.body);
    }
    let count = call("GET", "/api/note?countOnly=true", "");
    assert_eq!(count.body, r#"{"count":3}"#);
}

fn page_of_notes(method: &str, limit: usize, offset: usize) -> Answer {
    if method == "GET" {
        return call(
            method,
            &format!("/api/note?limit={limit}&offset={offset}"),
            "",
        );
    }
    let body = format!(r#"{{"entity":"note","limit":{limit},"offset":{offset}}}"#);

    call(method, "/api/query", &body)
}

fn ids_of_page(method: &str, limit: usize, offset: usize) -> Vec<String> {
    let answer = page_of_notes(method, limit, offset);
    assert_eq!(answer.status, 200, "{method}: {}", answer.body);
    let mut body = Value::Null;
    json::unmarshal(answer.body.as_bytes(), &mut body)
        .unwrap_or_else(|_| panic!("{method}: {}", answer.body));
    let Value::Array(items) = &body else {
        panic!("{method}: {}", answer.body);
    };

    items
        .iter()
        .map(|item| match item {
            Value::Null => "null".to_string(),
            Value::Object(m) => match m.get("id") {
                Some(Value::String(id)) => id.clone(),
                _ => panic!("{method}: {}", answer.body),
            },
            _ => panic!("{method}: {}", answer.body),
        })
        .collect()
}

#[test]
fn a_page_with_a_stored_null_keeps_its_size() {
    let (_setup, faulty) = faulty_store(false);
    notes();
    store_null("note", "n2");
    reopen();

    let count = call("GET", "/api/note?countOnly=true", "");
    assert_eq!(count.body, r#"{"count":3}"#);
    for method in ["GET", "POST"] {
        for limit in [1, 2] {
            let mut seen = Vec::new();
            for offset in (0..=3).step_by(limit) {
                let ids = ids_of_page(method, limit, offset);
                assert_eq!(
                    ids.len(),
                    limit.min(3 - offset),
                    "{method} {limit} {offset}"
                );
                seen.extend(ids);
            }
            assert_eq!(seen, ["n1", "null", "n3"], "{method} {limit}");
        }
    }

    note("n3", "gamma", 2.0, "UNREADABLE-MARK");
    reopen();
    faulty.switch.fail(true);
    for method in ["GET", "POST"] {
        refused(&page_of_notes(method, 2, 1), method);
    }
    assert!(faulty.switch.hits() > 0, "nothing was read");
}

#[test]
fn a_page_of_a_hundred_with_a_stored_null_is_full() {
    let (_setup, _faulty) = faulty_store(false);
    let ids: Vec<String> = (0..120).map(|n| format!("n{n:03}")).collect();
    for id in &ids {
        note(id, "alpha", 1.0, "");
    }
    store_null("note", "n050");
    reopen();

    let mut expected = ids[..100].to_vec();
    expected[50] = "null".to_string();
    for method in ["GET", "POST"] {
        let page = ids_of_page(method, 100, 0);
        assert_eq!(page.len(), 100, "{method}");
        assert_eq!(page, expected, "{method}");
    }
}

fn wait_until(limit: Duration, what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + limit;
    while !done() {
        assert!(Instant::now() < end, "timed out: {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn write_purchases() {
    write(
        "purchase",
        obj(vec![("id", s("p1")), ("price", Value::Number(10.0))]),
    );
    write_marked_purchase();
}

fn write_marked_purchase() {
    write(
        "purchase",
        obj(vec![
            ("id", s("p2")),
            ("price", Value::Number(20.0)),
            ("note", s("UNREADABLE-MARK")),
        ]),
    );
}

#[test]
fn readiness_does_not_depend_on_one_document() {
    let (_setup, faulty) = faulty_store(false);
    write_purchases();
    write("budgets", obj(vec![("id", s("b1"))]));
    post_read_hook("budgets", TOTAL_SCRIPT);
    reopen_as_server();

    faulty.switch.hold(true);
    let loading = thread::spawn(hook::prepare_indexes);
    wait_until(SOON, "the view reads its documents", || {
        faulty.switch.hits() > 0
    });
    assert!(hook::folds().views > 0);
    assert_eq!(call("GET", "/ready", "").status, 503);

    faulty.switch.fail(true);
    faulty.switch.hold(false);
    loading.join().expect("the hooks were not loaded");
    wait_until(SOON, "ready after the failed read", || {
        call("GET", "/ready", "").status == 200
    });

    let failed = faulty.switch.hits();
    let ready = boot::new_http_handler(boot::new_router());
    let end = Instant::now() + PAST_RETRY;
    while Instant::now() < end {
        assert_eq!(send(&ready, "GET", "/ready", "").status, 200);
        thread::sleep(Duration::from_millis(20));
    }
    let retries = faulty.switch.hits() - failed;
    assert!(
        (1..10).contains(&retries),
        "the view was retried {retries} times"
    );

    faulty.switch.fail(false);
    wait_until(PAST_RETRY, "the view is built", || hook::folds().bytes > 0);
    assert_eq!(call("GET", "/ready", "").status, 200);
    let total = call("GET", "/api/budgets/b1", "");
    assert!(total.body.contains(r#""spent":30"#), "{}", total.body);

    let built = faulty.switch.hits();
    faulty.switch.hold(true);
    hook::reset_query_cache();
    wait_until(SOON, "the emptied view reads its documents", || {
        faulty.switch.hits() > built
    });
    assert_eq!(call("GET", "/ready", "").status, 503);
}

#[test]
fn readiness_survives_a_failed_view_update() {
    let (_setup, faulty) = faulty_store(false);
    write(
        "purchase",
        obj(vec![("id", s("p1")), ("price", Value::Number(10.0))]),
    );
    write("budgets", obj(vec![("id", s("b1"))]));
    post_read_hook("budgets", TOTAL_SCRIPT);
    reopen();
    hook::prepare_indexes();
    assert_eq!(call("GET", "/api/budgets/b1", "").status, 200);
    assert!(hook::folds().bytes > 0);

    write_marked_purchase();
    storage::engine()
        .expect("the storage engine is not open")
        .checkpoint()
        .unwrap_or_else(|err| panic!("the checkpoint failed: {err}"));
    faulty.switch.fail(true);
    refused(
        &call("GET", "/api/budgets/b1", ""),
        "a total that cannot be updated",
    );

    assert!(faulty.switch.hits() > 0, "no read failed");
    assert_eq!(call("GET", "/ready", "").status, 200);

    faulty.switch.fail(false);
    let total = call("GET", "/api/budgets/b1", "");
    assert_eq!(total.status, 200, "{}", total.body);
    assert!(total.body.contains(r#""spent":30"#), "{}", total.body);
}

fn user_with(name: &str, entity: &str, right: Option<Permission>) {
    security::create_basic_user(&BasicUser {
        username: name.as_bytes().to_vec(),
        password: format!("{name}-password").into_bytes(),
        role: Role::user(),
    })
    .unwrap_or_else(|_| panic!("the user {name} was not created"));
    let mut rights = acl::Acl {
        username: name.as_bytes().to_vec(),
        entity: entity.as_bytes().to_vec(),
        permissions: acl::new_permissions(),
    };
    if let Some(right) = right {
        rights.grant(right);
    }
    api::write_entity(acl::ACL_ENTITY.as_bytes(), &mut rights.to_data_map());
}

fn presence_for(name: &str, id: &str) -> (u16, String) {
    let session = security::create_session(
        name.as_bytes(),
        Role::user(),
        std::time::Duration::from_secs(3600),
    )
    .unwrap_or_default();
    let mut req = Request::new();
    req.header
        .set_cookie(security::SESSION_COOKIE_NAME, &session.id);
    req.header.set_method("GET");
    req.set_request_uri(format!("/api/note/{id}/exists"));
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    boot::new_http_handler(boot::new_router())(&mut ctx);

    (
        ctx.response.status_code(),
        String::from_utf8_lossy(ctx.response.body()).into_owned(),
    )
}

#[test]
fn presence_follows_the_permissions() {
    let (_setup, faulty) = faulty_store_with(false, |cfg| {
        cfg.security.authentication.enabled = true;
        cfg.security.authentication.mode = "user".to_string();
    });
    user_with("reader", "note", Some(Permission::Read));
    user_with("owner", "note", Some(Permission::OwningRead));
    user_with("stranger", "note", None);
    note("n1", "one", 1.0, "UNREADABLE-MARK");
    note("n2", "two", 2.0, "plain");
    store_null("note", "n3");
    reopen();

    let yes = (200, r#"{"exists": true}"#.to_string());
    let no = (200, r#"{"exists": false}"#.to_string());
    let denied = (403, "Access denied".to_string());
    assert_eq!(presence_for("reader", "n2"), yes);
    assert_eq!(presence_for("owner", "n2"), denied);
    assert_eq!(presence_for("stranger", "n2"), denied);

    faulty.switch.fail(true);
    assert_eq!(presence_for("reader", "n1"), yes);
    assert_eq!(presence_for("owner", "n1"), (500, FAILURE.to_string()));
    assert_eq!(presence_for("stranger", "n1"), denied);
    for user in ["reader", "owner", "stranger"] {
        assert_eq!(presence_for(user, "absent"), no, "{user}");
    }
    assert_eq!(presence_for("reader", "n3"), no);
}

#[test]
fn an_account_left_out_gets_its_rights_later() {
    let (_setup, faulty) = faulty_store_with(false, |cfg| {
        cfg.security.authentication.enabled = true;
        cfg.security.authentication.mode = "user".to_string();
    });
    user_with("boss", "note", Some(Permission::Read));
    user_with("UNREADABLE-MARK", "note", Some(Permission::Read));
    note("n1", "one", 1.0, "");
    reopen();
    let rights = || api::entity_exists(acl::ACL_ENTITY.as_bytes(), b"UNREADABLE-MARK::fresh");

    faulty.switch.fail(true);
    api::write_entity(b"fresh", &mut obj(vec![("id", s("f1"))]));
    acl::init_acl().unwrap_or_else(|err| panic!("the rights were not completed: {err}"));
    assert!(faulty.switch.hits() > 0);
    assert!(api::entity_exists(
        acl::ACL_ENTITY.as_bytes(),
        b"boss::fresh"
    ));
    assert!(!rights());
    acl::init_acl().unwrap_or_else(|err| panic!("the rights were not completed: {err}"));
    assert!(!rights());

    faulty.switch.fail(false);
    acl::init_acl().unwrap_or_else(|err| panic!("the rights were not completed: {err}"));
    assert!(rights());
}

const RANK_SCRIPTS: [&str; 3] = [
    r#"function postRead(ctx) {
  var rows = ctx.query("note", {})
  var total = 0
  for (var i = 0; i < rows.length; i++) {
    total += rows[i].rank
  }
  ctx.entity.total = total
}"#,
    r#"function postRead(ctx) {
  var rows = ctx.query("note", { title: { lt: "zzzz" } })
  var total = 0
  for (var i = 0; i < rows.length; i++) {
    total += rows[i].rank
  }
  ctx.entity.total = total
}"#,
    r#"function postRead(ctx) {
  try {
    var rows = ctx.query("note", {})
    var total = 0
    for (var i = 0; i < rows.length; i++) {
      total += rows[i].rank
    }
    ctx.entity.total = total
  } catch (e) {
    ctx.entity.total = -1
  }
}"#,
];

#[test]
fn a_hook_total_is_whole_or_refused() {
    for script in RANK_SCRIPTS {
        let (_setup, faulty) = faulty_store(false);
        notes();
        write("tally", obj(vec![("id", s("t1"))]));
        post_read_hook("tally", script);
        reopen();

        faulty.switch.fail(true);
        hook::reset_query_cache();
        refused(&call("GET", "/api/tally/t1", ""), script);
        refused(&call("GET", "/api/tally/t1", ""), script);
        assert!(faulty.switch.hits() > 0, "nothing was read: {script}");

        faulty.switch.fail(false);
        let answer = call("GET", "/api/tally/t1", "");
        assert_eq!(answer.status, 200, "{script}: {}", answer.body);
        assert!(
            answer.body.contains(r#""total":4"#),
            "{script}: {}",
            answer.body
        );
    }
}

const SUM_SCRIPT: &str = r#"function postRead(ctx) {
  ctx.entity.spent = ctx.sum("purchase", {}, "price")
}"#;

fn purchases_with_total(script: &str) {
    write_purchases();
    write("budgets", obj(vec![("id", s("b1"))]));
    post_read_hook("budgets", script);
    reopen();
}

fn damage(entity: &str, id: &str) {
    let engine = storage::engine().expect("the storage engine is not open");
    engine
        .update(|tx| {
            tx.put_bytes(
                entity.as_bytes(),
                id.as_bytes(),
                b"{broken".to_vec(),
                Some(obj(vec![("id", s(id))])),
            )
        })
        .unwrap_or_else(|err| panic!("cannot damage the document: {err}"));
}

fn spent_is(total: u32) {
    let answer = call("GET", "/api/budgets/b1", "");
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert!(
        answer.body.contains(&format!(r#""spent":{total}"#)),
        "{}",
        answer.body
    );
}

#[test]
fn a_new_total_decodes_every_document() {
    let (_setup, _faulty) = faulty_store(false);
    purchases_with_total(TOTAL_SCRIPT);
    damage("purchase", "p2");
    hook::prepare_indexes();

    refused(&call("GET", "/api/budgets/b1", ""), "a new total");
    assert_eq!(call("GET", "/ready", "").status, 200);
    refused(&call("GET", "/api/budgets/b1", ""), "a new total again");
}

#[test]
fn a_kept_total_decodes_what_changed() {
    let (_setup, _faulty) = faulty_store(false);
    purchases_with_total(TOTAL_SCRIPT);
    hook::prepare_indexes();
    spent_is(30);
    assert!(hook::folds().bytes > 0);

    damage("purchase", "p2");

    refused(&call("GET", "/api/budgets/b1", ""), "a kept total");
    assert_eq!(call("GET", "/ready", "").status, 200);
}

#[test]
fn a_kept_sum_decodes_what_changed() {
    let (_setup, _faulty) = faulty_store(false);
    purchases_with_total(SUM_SCRIPT);
    spent_is(30);

    damage("purchase", "p2");

    refused(&call("GET", "/api/budgets/b1", ""), "a kept sum");
}

#[test]
fn deleting_the_document_brings_the_total_back() {
    let (_setup, _faulty) = faulty_store(false);
    purchases_with_total(TOTAL_SCRIPT);
    damage("purchase", "p2");
    refused(&call("GET", "/api/budgets/b1", ""), "before the delete");

    let answer = call("DELETE", "/api/purchase/p2", "");
    assert_eq!(answer.status, 204, "{}", answer.body);

    spent_is(10);
}

#[test]
fn a_stored_null_is_no_part_of_a_total() {
    let (_setup, _faulty) = faulty_store(false);
    purchases_with_total(TOTAL_SCRIPT);
    store_null("purchase", "p2");
    hook::prepare_indexes();

    spent_is(10);
    assert!(hook::folds().bytes > 0);
}
