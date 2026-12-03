use super::settings::{INVALID_JSON, ONE_OBJECT, field, object};
use crate::{Body, State, fail, full, response};
use hyper::{Method, Request, Response, StatusCode, body::Incoming, header};
use percent_encoding::percent_decode_str;
use std::borrow::Cow;

pub(super) struct Target {
    thread: Option<String>,
    message: Option<String>,
}

impl Target {
    pub(super) fn parse(path: &str) -> Option<Self> {
        let mut parts = path.strip_prefix('/')?.split('/').map(percent_decode_str);
        let threads = parts.next()?;
        let thread = parts.next()?;
        let messages = parts.next()?;
        let message = parts.next()?;
        let reaction = parts.next()?;
        if parts.next().is_some()
            || !threads.eq(b"threads".iter().copied())
            || !messages.eq(b"messages".iter().copied())
            || !reaction.eq(b"reaction".iter().copied())
            || thread.clone().next().is_none()
            || message.clone().next().is_none()
        {
            return None;
        }
        Some(Self {
            thread: thread.decode_utf8().ok().map(Cow::into_owned),
            message: message.decode_utf8().ok().map(Cow::into_owned),
        })
    }

    pub(super) async fn reply(self, state: &State, request: Request<Incoming>) -> Response<Body> {
        if request.method() != Method::PUT {
            let mut reply = response(
                StatusCode::METHOD_NOT_ALLOWED,
                "text/plain; charset=utf-8",
                full("Method Not Allowed\n"),
            );
            reply
                .headers_mut()
                .insert(header::ALLOW, header::HeaderValue::from_static("PUT"));
            return reply;
        }
        let Some(thread) = self.thread else {
            return missing_thread();
        };
        let exists = state.lock().unwrap().has_thread(&thread);
        match exists {
            Ok(true) => {}
            Ok(false) => return missing_thread(),
            Err(err) => return server_error(err),
        }
        let input = match decode(request.into_body()).await {
            Ok(input) => input,
            Err(message) => return fail(StatusCode::BAD_REQUEST, "invalid_request", message),
        };
        let Some(message) = self.message else {
            return unavailable();
        };
        let result =
            state
                .lock()
                .unwrap()
                .react_as_user(&thread, &message, &input.emoji, input.remove);
        match result {
            Ok(Some(message)) => match polymux_settings::to_json(&message) {
                Some(json) => response(
                    StatusCode::OK,
                    "application/json",
                    full(format!("{json}\n")),
                ),
                None => server_error("message could not be encoded"),
            },
            Ok(None) => unavailable(),
            Err(err) => server_error(err),
        }
    }
}

#[derive(Default)]
struct Input {
    emoji: String,
    remove: bool,
}

async fn decode(body: Incoming) -> Result<Input, &'static str> {
    let (fields, trailing) = object(body).await?;
    let mut input = Input::default();
    for (name, value) in fields.0 {
        match name.as_str() {
            "emoji" => {
                if let Some(emoji) = field(&value)? {
                    input.emoji = emoji;
                }
            }
            "remove" => {
                if let Some(remove) = field(&value)? {
                    input.remove = remove;
                }
            }
            _ => return Err(INVALID_JSON),
        }
    }
    if trailing {
        return Err(ONE_OBJECT);
    }
    Ok(input)
}

fn missing_thread() -> Response<Body> {
    fail(
        StatusCode::NOT_FOUND,
        "not_found",
        "Conversation not found.",
    )
}

fn unavailable() -> Response<Body> {
    fail(
        StatusCode::BAD_REQUEST,
        "reaction",
        "This reaction or message is unavailable.",
    )
}

fn server_error(err: impl std::fmt::Display) -> Response<Body> {
    eprintln!("reaction request failed: {err}");
    fail(
        StatusCode::INTERNAL_SERVER_ERROR,
        "server",
        "The server could not complete this request.",
    )
}
