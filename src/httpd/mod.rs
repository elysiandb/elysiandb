mod args;
mod bufio;
mod bytesconv;
mod chunked;
mod conn;
mod cookie;
mod ctx;
mod date;
mod header;
mod headerscanner;
mod intake;
mod listed;
mod listener;
mod mime;
mod multipart;
mod poller;
mod received;
mod request;
mod response;
mod server;
mod status;
mod textproto;
mod uri;
mod workers;

#[cfg(target_os = "linux")]
#[path = "sys_linux.rs"]
mod sys;

#[cfg(not(target_os = "linux"))]
#[path = "sys_bsd.rs"]
mod sys;

pub use args::Args;
pub use bufio::{BufReader, PeekErr, ReadErr, SliceErr};
pub(crate) use bytesconv::append_quoted_path;
pub use bytesconv::{append_http_date, parse_uint};
pub use chunked::{ChunkedError, ChunkedReader, is_chunked_error};
pub use conn::{ConnHandle, HijackConn};
pub use cookie::{Cookie, CookieError, CookieSameSite};
pub use ctx::{HijackHandler, MATCHED_ROUTE_PATH_PARAM, RequestCtx};
pub use date::server_date;
pub use header::*;
pub(crate) use listed::Listed;
pub use listener::{ListenError, bind_tcp4};
pub(crate) use listener::{Wait, WakePipe, wait_readable};
pub use mime::{MediaParams, MediaTypeError, parse_media_type};
pub use multipart::{
    FileHeader, Form, MultipartError, Part, Reader as MultipartReader, read_multipart_form,
    write_multipart_form,
};
pub(crate) use poller::{Host, Interest, Parked, Poller};
pub use request::{
    DEFAULT_MAX_REQUEST_BODY_SIZE, MSG_BAD_REQUEST, MSG_BODY_TOO_LARGE, MSG_HEADER_TOO_LARGE,
    MSG_REQUEST_TIMEOUT, MultipartFormError, REASON_BODY_TOO_LARGE,
    REASON_DUPLICATE_CONTENT_LENGTH, REASON_INCOMPLETE_HEAD, REASON_INVALID_CHUNKED_BODY,
    REASON_INVALID_CONTENT_LENGTH, REASON_INVALID_HEADER_LINE, REASON_INVALID_MULTIPART_BODY,
    REASON_INVALID_REQUEST_LINE, REASON_UNSUPPORTED_VERSION, Request,
};
pub use response::{Response, StreamWriter, StreamWriterFn};
pub use server::{
    Admission, CutLabels, DEFAULT_CONCURRENCY, Handler, HeaderReceived, Long, LongPlace,
    MSG_SERVER_BUSY, MSG_TOO_MANY_CONNECTIONS, PathObserver, PathView, RequestConfig, Reserved,
    Server, ServerConfig, ShutdownError, handler,
};
pub(crate) use server::{Rescue, Unsettled};
pub use status::*;
pub(crate) use sys::{TCP_KEEPIDLE_OPTION, somaxconn};
pub use textproto::{MimeHeader, canonical_mime_header_key, header_get as mime_header_get};
pub(crate) use uri::has_http_prefix;
pub use uri::{URI, UriError, normalize_path};
pub use workers::{
    Lane, PoolView, RESERVE_WORKERS, RESERVED_QUEUE, worker_limit, worker_limit_for,
};
pub(crate) use workers::{Pool, pool};
