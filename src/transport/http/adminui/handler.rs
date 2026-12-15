use crate::adminui;
use crate::gocompat::path;
use crate::httpd::{RequestCtx, STATUS_NOT_FOUND};

const INDEX: &[u8] = b"dist/index.html";

pub fn is_built() -> bool {
    adminui::read_file(INDEX).is_some()
}

pub fn admin_ui_handler(ctx: &mut RequestCtx) {
    let mut p = ctx.path().to_vec();

    if p == b"/admin" || p == b"/admin/" {
        p = b"/admin/index.html".to_vec();
    }

    let rel = path::clean(
        p.strip_prefix(b"/admin".as_slice())
            .unwrap_or(b"/".as_slice()),
    );

    let mut fs_path = b"dist".to_vec();
    fs_path.extend_from_slice(&rel);

    let Some(data) = adminui::read_file(&fs_path) else {
        let Some(index) = adminui::read_file(INDEX) else {
            ctx.set_status_code(STATUS_NOT_FOUND);
            return;
        };
        ctx.set_content_type("text/html");
        ctx.set_static_body(index);
        return;
    };

    match path::ext(&fs_path) {
        b".js" => ctx.set_content_type("text/javascript"),
        b".css" => ctx.set_content_type("text/css"),
        b".html" => ctx.set_content_type("text/html"),
        b".svg" => ctx.set_content_type("image/svg+xml"),
        b".png" => ctx.set_content_type("image/png"),
        b".ico" => ctx.set_content_type("image/x-icon"),
        _ => {}
    }

    ctx.set_static_body(data);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::httpd::{Request, STATUS_OK};

    fn get(path: &str) -> RequestCtx {
        let mut req = Request::new();
        req.set_request_uri(path);
        let mut ctx = RequestCtx::new();
        ctx.init(&req, None);
        admin_ui_handler(&mut ctx);
        ctx
    }

    fn assert_answer(path: &str, file: &'static [u8], content_type: &str) {
        let ctx = get(path);
        assert_eq!(ctx.response.status_code(), STATUS_OK, "{path}");
        assert!(std::ptr::eq(ctx.response.body_bytes(), file), "{path}");
        assert_eq!(
            ctx.response.header.content_type(),
            content_type.as_bytes(),
            "{path}"
        );
    }

    #[test]
    fn test_every_file_is_answered_by_reference_with_its_type() {
        let files = adminui::files();
        assert!(!files.is_empty());
        for (name, file) in files {
            let content_type = match path::ext(name.as_bytes()) {
                b".js" => "text/javascript",
                b".html" => "text/html",
                _ => "text/plain; charset=utf-8",
            };
            assert_answer(&format!("/admin/{name}"), file, content_type);
        }
    }

    #[test]
    fn test_other_paths_are_answered_with_the_index_by_reference() {
        let index = adminui::read_file(INDEX).expect("the index");
        for path in ["/admin", "/admin/", "/admin/nope/deep"] {
            assert_answer(path, index, "text/html");
        }
    }
}
