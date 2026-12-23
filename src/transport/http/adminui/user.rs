use crate::durable::find_errno;
use crate::gocompat::json;
use crate::httpd::{
    RequestCtx, STATUS_BAD_REQUEST, STATUS_INSUFFICIENT_STORAGE, STATUS_INTERNAL_SERVER_ERROR,
    STATUS_NO_CONTENT, STATUS_SERVICE_UNAVAILABLE, STATUS_TOO_MANY_REQUESTS, STATUS_UNAUTHORIZED,
};
use crate::json_struct;
use crate::security::{self, ByteString, Role, SecurityError};
use crate::transport::http::observe;

json_struct! {
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct LoginRequest {
        pub username: String => "username",
        pub password: String => "password",
        pub token: bool => "token" [omitempty],
    }
}

json_struct! {
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct UserResponse {
        pub username: ByteString => "username",
        pub role: Role => "role",
    }
}

json_struct! {
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    struct TokenResponse {
        username: ByteString => "username",
        role: Role => "role",
        token: String => "token",
        expires_at: i64 => "expires_at",
    }
}

pub fn login_controller(ctx: &mut RequestCtx) {
    let mut req = LoginRequest::default();
    if json::unmarshal(ctx.post_body(), &mut req).is_err() {
        ctx.set_status_code(STATUS_BAD_REQUEST);
        return;
    }

    let source = security::login_source_for_password(ctx);
    let (user, retry_after, ok) =
        security::authenticate_user_from(req.username.as_bytes(), req.password.as_bytes(), source);
    if !retry_after.is_zero() {
        ctx.response.header.set(
            "Retry-After",
            security::retry_after_seconds(retry_after).to_string(),
        );
        ctx.set_status_code(STATUS_TOO_MANY_REQUESTS);
        return;
    }

    if ok && user.as_ref().is_some_and(|u| !u.role.is_admin()) {
        security::log_failed_login(
            req.username.as_bytes(),
            source,
            security::LOGIN_FAILURE_NOT_ADMIN,
        );
    }

    let user = match user {
        Some(user) if ok && user.role.is_admin() => user,
        _ => {
            ctx.set_status_code(STATUS_UNAUTHORIZED);
            return;
        }
    };

    let opened = if req.token {
        security::create_session_token(&user)
    } else {
        security::create_verified_session(&user, security::SESSION_TTL)
    };

    let session = match opened {
        Ok(Some(session)) => session,
        Ok(None) => {
            security::record_refused_login(req.username.as_bytes(), source);
            ctx.set_status_code(STATUS_UNAUTHORIZED);
            return;
        }
        Err(err) => {
            observe::set_error(ctx, &err);
            ctx.set_status_code(STATUS_INTERNAL_SERVER_ERROR);
            return;
        }
    };

    if !req.token {
        security::set_session_cookie(ctx, &session);
    }
    security::log_login(&user.username, source);

    let username = ByteString(user.username);
    let role = user.role;
    let body = if req.token {
        json::marshal(&TokenResponse {
            username,
            role,
            token: session.id,
            expires_at: session.expires_at,
        })
    } else {
        json::marshal(&UserResponse { username, role })
    }
    .unwrap_or_default();

    ctx.set_content_type("application/json");
    ctx.set_body(body);
}

const LOGOUT_NOT_SAVED: &str = r#"{"error":"the session is closed, but this could not be saved: it may be accepted again after a restart of the server"}"#;

pub fn logout_failure_status(err: &SecurityError) -> u16 {
    match err {
        SecurityError::Fs(cause) if find_errno(cause, libc::ENOSPC) => STATUS_INSUFFICIENT_STORAGE,
        SecurityError::Fs(_) => STATUS_SERVICE_UNAVAILABLE,
        _ => STATUS_INTERNAL_SERVER_ERROR,
    }
}

pub fn logout_controller(ctx: &mut RequestCtx) {
    let presented = security::presented_session(ctx);
    let removed = if presented.id.is_empty() {
        Ok(())
    } else {
        security::delete_session(&presented.id)
    };

    security::log_logout(&security::get_current_username(ctx));
    if !presented.is_token {
        security::clear_session_cookie(ctx);
    }

    let Err(err) = removed else {
        ctx.set_status_code(STATUS_NO_CONTENT);
        return;
    };

    observe::set_error(ctx, &err);
    ctx.set_status_code(logout_failure_status(&err));
    ctx.set_content_type("application/json");
    ctx.set_body_string(LOGOUT_NOT_SAVED);
}

pub fn me_controller(ctx: &mut RequestCtx) {
    let session = match security::current_session(ctx) {
        Ok(Some(session)) => session,
        _ => {
            ctx.set_status_code(STATUS_UNAUTHORIZED);
            return;
        }
    };

    let resp = UserResponse {
        username: session.username,
        role: session.role,
    };

    let body = json::marshal(&resp).unwrap_or_default();
    ctx.set_content_type("application/json");
    ctx.set_body(body);
}
