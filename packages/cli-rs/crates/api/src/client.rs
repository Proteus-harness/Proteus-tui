//! Sends generated calls with the client's base URL, credentials and per-call headers.

use std::sync::Arc;

use base64::Engine;
use bytes::Bytes;
use opencode_api_types::de::well_formed;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::error::{DeclaredError, Error};
use crate::query;
use crate::transport::{Request, Reqwest, Response, SseResponse, Transport};

/// The query parameter the server reads credentials from when a request cannot carry headers.
pub const AUTH_TOKEN_QUERY: &str = "auth_token";

/// HTTP Basic credentials can travel in the `authorization` header or the `auth_token` query parameter.
#[derive(Clone, PartialEq, Eq)]
pub enum Auth {
    /// `authorization: Basic base64(username:password)`.
    Basic { username: String, password: String },
    /// `?auth_token=base64(username:password)`.
    Query { username: String, password: String },
}

impl Auth {
    /// Basic credentials with the user name the CLI uses for its local service.
    pub fn password(password: impl Into<String>) -> Self {
        Self::Basic { username: "opencode".to_owned(), password: password.into() }
    }

    /// `base64(username:password)`, the value of the header after `Basic ` and of `auth_token`.
    pub fn token(&self) -> String {
        let (Self::Basic { username, password } | Self::Query { username, password }) = self;
        base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"))
    }
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (kind, username) = match self {
            Self::Basic { username, .. } => ("Basic", username),
            Self::Query { username, .. } => ("Query", username),
        };
        write!(f, "Auth::{kind} {{ username: {username:?}, password: <redacted> }}")
    }
}

/// The API client. Cheap to clone.
#[derive(Clone)]
pub struct Client {
    base_url: url::Url,
    auth: Option<Auth>,
    headers: Vec<(String, String)>,
    transport: Arc<dyn Transport>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("base_url", &self.base_url.as_str())
            .field("auth", &self.auth)
            .finish_non_exhaustive()
    }
}

impl Client {
    /// A client on the `reqwest` transport.
    pub fn new(base_url: &str) -> Result<Self, Error> {
        Self::with_transport(base_url, Arc::new(Reqwest::default()))
    }

    pub fn with_transport(base_url: &str, transport: Arc<dyn Transport>) -> Result<Self, Error> {
        let mut base_url = crate::js::parse_url(base_url).map_err(|error| match error {
            crate::js::UrlError::NonAsciiHost(_) => Error::Transport(error.to_string()),
            error => Error::Transport(format!("{base_url}: {error}")),
        })?;
        // A leading slash would replace any path prefix on the base URL, so paths join relative to it.
        if !base_url.path().ends_with('/') {
            let path = format!("{}/", base_url.path());
            base_url.set_path(&path);
        }
        Ok(Self { base_url, auth: None, headers: Vec::new(), transport })
    }

    pub fn auth(mut self, auth: Auth) -> Self {
        self.auth = Some(auth);
        self
    }

    /// Adds a header to every request.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        set_header(&mut self.headers, name.into(), value.into());
        self
    }

    /// A copy of this client that adds a header to every request.
    pub fn with_header(&self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.clone().header(name, value)
    }

    pub fn base_url(&self) -> &url::Url {
        &self.base_url
    }

    pub fn credentials(&self) -> Option<&Auth> {
        self.auth.as_ref()
    }

    pub fn transport(&self) -> &Arc<dyn Transport> {
        &self.transport
    }

    /// The URL of `path` (which starts with `/`) on this server, with `query` and no credentials. A path that resolves
    /// to another origin, such as `/https://elsewhere/`, is an error, so the server's credentials never leave it.
    pub fn url(&self, path: &str, query: &[(String, String)]) -> Result<url::Url, Error> {
        let mut url = crate::js::join_url(&self.base_url, path.trim_start_matches('/'))
            .map_err(|error| Error::Transport(format!("{path}: {error}")))?;
        let base = &self.base_url;
        if (url.scheme(), url.host(), url.port_or_known_default())
            != (base.scheme(), base.host(), base.port_or_known_default())
        {
            return Err(Error::Transport(format!("{path}: not on the server {}", base.origin().ascii_serialization())));
        }
        if !query.is_empty() {
            url.set_query(Some(&query::encode(query)));
        }
        Ok(url)
    }

    /// Builds the request for `call`, as `prepare` does in TypeScript.
    pub fn prepare(&self, call: Call) -> Result<Request, Error> {
        let mut query = call.query;
        if let Some(auth @ Auth::Query { .. }) = &self.auth {
            query.push((AUTH_TOKEN_QUERY.to_owned(), auth.token()));
        }
        let url = self.url(&call.path, &query)?;
        let mut headers = Vec::new();
        if let Some(auth @ Auth::Basic { .. }) = &self.auth {
            headers.push(("authorization".to_owned(), format!("Basic {}", auth.token())));
        }
        for (name, value) in self.headers.iter().chain(&call.headers) {
            set_header(&mut headers, name.clone(), value.clone());
        }
        let body = match call.body {
            None => None,
            Some(Body::Bytes(bytes)) => {
                default_header(&mut headers, "content-type", "application/octet-stream");
                Some(bytes)
            }
            Some(Body::Json(value)) => {
                default_header(&mut headers, "content-type", "application/json");
                Some(Bytes::from(serde_json::to_vec(&value).map_err(encode_error)?))
            }
        };
        Ok(Request { method: call.method, url, headers, body })
    }

    async fn execute(&self, call: Call) -> Result<Response, Error> {
        let success = call.success_status;
        let declared = call.declared_statuses;
        let request = self.prepare(call)?;
        let response = self.transport.send(request).await.map_err(Error::Transport)?;
        if response.status != success {
            return Err(response_error(response, declared).await);
        }
        Ok(response)
    }

    /// Sends `call` and decodes the JSON body as `T`. Public so a caller can read a response as
    /// `serde_json::Value`, as the TypeScript Promise client returns it, without the typed decode.
    pub async fn json<T: DeserializeOwned>(&self, call: Call) -> Result<T, Error> {
        let bytes = json_body(self.execute(call).await?).await?;
        // Reads the value only, so bytes after it are not checked.
        let decode = |bytes: &[u8]| T::deserialize(&mut serde_json::Deserializer::from_slice(bytes));
        decode(&bytes)
            .or_else(|error| well_formed(&bytes).map_or(Err(error), |bytes| decode(&bytes)))
            .map_err(|error| Error::MalformedResponse(error.to_string()))
    }

    /// Send an owned prompt after its optimistic admission. The generated
    /// call owns its JSON fields, so release the input before HTTP encoding
    /// and waiting for the full typed reply. The regular borrowed endpoint
    /// remains available for a caller that needs to reuse its input.
    pub async fn session_prompt_owned(
        &self,
        input: crate::generated::SessionPromptInput,
    ) -> Result<crate::generated::SessionPromptOutput, Error> {
        // Preserve the existing several-inline request path. A single large
        // inline URI can donate its required string before serializing the body.
        let mut inline = input.files.as_deref().unwrap_or_default().iter().filter(|file| file.uri.starts_with("data:"));
        let first = inline.next();
        if inline.next().is_none() {
            if first.is_some_and(|file| large_inline_uri(&file.uri)) {
                return self.data(owned_inline_prompt_call(input)?).await;
            }
            return self.session_prompt(&input).await;
        }
        let call = Self::session_prompt_call(&input)?;
        drop(input);
        self.data(call).await
    }

    pub(crate) async fn data<T: DeserializeOwned>(&self, call: Call) -> Result<T, Error> {
        #[derive(serde::Deserialize)]
        struct Data<T> {
            data: T,
        }
        self.json::<Data<T>>(call).await.map(|value| value.data)
    }

    /// Sends `call` and accepts any 2xx status: the JSON body, or `null` without one. For a caller that does not know
    /// which status a call answers with, such as a plugin's fetch. Any other status is an error: a declared error when
    /// the body is a JSON object with a tag or a message, else the status with the body's text.
    pub async fn reply(&self, call: Call) -> Result<Value, Error> {
        let request = self.prepare(call)?;
        let response = self.transport.send(request).await.map_err(Error::Transport)?;
        if !(200..300).contains(&response.status) {
            return Err(status_error(response).await);
        }
        let bytes = response.transient_bytes().await.map_err(Error::Transport)?;
        if bytes.is_empty() {
            return Ok(Value::Null);
        }
        from_slice(&bytes).map_err(|error| Error::MalformedResponse(error.to_string()))
    }

    /// [`Client::reply`] for a body that is not JSON, such as a file the server reads: its bytes on any 2xx status.
    pub async fn reply_bytes(&self, call: Call) -> Result<Bytes, Error> {
        let request = self.prepare(call)?;
        let response = self.transport.send(request).await.map_err(Error::Transport)?;
        if !(200..300).contains(&response.status) {
            return Err(status_error(response).await);
        }
        response.bytes().await.map_err(Error::Transport)
    }

    /// Sends `call` and expects no body. Public so a caller can send a body with its own key order.
    pub async fn empty(&self, call: Call) -> Result<(), Error> {
        self.execute(call).await.map(|_| ())
    }

    pub(crate) async fn binary(&self, call: Call) -> Result<Bytes, Error> {
        let response = self.execute(call).await?;
        response.bytes().await.map_err(Error::Transport)
    }

    pub(crate) async fn sse<T>(&self, call: Call) -> Result<SseResponse<T>, Error> {
        let response = self.execute(call).await?;
        if !is_content_type(&response, "text/event-stream") {
            return Err(Error::UnsupportedContentType(response.header("content-type").map(str::to_owned)));
        }
        Ok(SseResponse::new(response))
    }
}

/// One request a generated method describes.
#[derive(Debug)]
pub struct Call {
    pub method: &'static str,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
    pub body: Option<Body>,
    pub success_status: u16,
    pub declared_statuses: &'static [u16],
}

pub use opencode_api_types::call::Body;

/// The call a generated builder describes ([`opencode_api_types::client`]), to send with this client: an input that did
/// not serialize is the error.
impl<T> TryFrom<opencode_api_types::call::Call<T>> for Call {
    type Error = Error;

    fn try_from(call: opencode_api_types::call::Call<T>) -> Result<Self, Error> {
        if let Some(error) = call.error {
            return Err(Error::Transport(error));
        }
        Ok(Self {
            method: call.method,
            path: call.path,
            query: call.query,
            headers: call.headers,
            body: call.body,
            success_status: call.success_status,
            declared_statuses: call.declared_statuses,
        })
    }
}

impl Call {
    pub fn new(method: &'static str, path: String, success_status: u16, declared_statuses: &'static [u16]) -> Self {
        Self { method, path, query: Vec::new(), headers: Vec::new(), body: None, success_status, declared_statuses }
    }

    /// Adds a query value, bracket-encoded like `appendQuery`.
    pub fn query<T: Serialize + ?Sized>(&mut self, key: &str, value: &T) -> Result<(), Error> {
        query::append(&mut self.query, key, &serde_json::to_value(value).map_err(encode_error)?);
        Ok(())
    }

    /// Sets a header from an input field; `null` is skipped.
    pub fn header<T: Serialize + ?Sized>(&mut self, name: &str, value: &T) -> Result<(), Error> {
        let value = serde_json::to_value(value).map_err(encode_error)?;
        if !value.is_null() {
            set_header(&mut self.headers, name.to_owned(), query::js_string(&value));
        }
        Ok(())
    }

    /// Starts a JSON object body; [`Call::field`] fills it.
    pub fn object(&mut self) {
        self.body = Some(Body::Json(Value::Object(serde_json::Map::new())));
    }

    pub fn field<T: Serialize + ?Sized>(&mut self, key: &str, value: &T) -> Result<(), Error> {
        let value = serde_json::to_value(value).map_err(encode_error)?;
        if let Some(Body::Json(Value::Object(map))) = &mut self.body {
            map.insert(key.to_owned(), value);
        }
        Ok(())
    }

    /// Sets the whole JSON body, for payloads that are not flattened into fields.
    pub fn json<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Error> {
        self.body = Some(Body::Json(serde_json::to_value(value).map_err(encode_error)?));
        Ok(())
    }

    pub fn bytes(&mut self, value: Bytes) {
        self.body = Some(Body::Bytes(value));
    }
}

// Keep the generated endpoint and every optional field/order it produces. Only
// donate a required inline URI string, which serializes as a string even when empty.
fn large_inline_uri(uri: &str) -> bool {
    uri.len() >= 128 * 1024 && uri.starts_with("data:")
}

fn owned_inline_prompt_call(mut input: crate::generated::SessionPromptInput) -> Result<Call, Error> {
    let Some((at, file)) =
        input.files.iter_mut().flatten().enumerate().find(|(_, file)| large_inline_uri(&file.uri))
    else {
        return Client::session_prompt_call(&input);
    };
    let uri = std::mem::take(&mut file.uri);
    let mut call = Client::session_prompt_call(&input);
    if let Ok(built) = &mut call
        && let Some(Body::Json(value)) = &mut built.body
        && let Some(slot) =
            value.get_mut("files").and_then(|files| files.get_mut(at)).and_then(|file| file.get_mut("uri"))
        && slot.as_str() == Some("")
    {
        *slot = Value::String(uri);
        return call;
    }
    // If a later generated builder changes the required field shape, fall
    // back to the original builder with the original input restored.
    drop(call);
    if let Some(files) = &mut input.files {
        files[at].uri = uri;
    }
    Client::session_prompt_call(&input)
}

/// A path parameter: `String(value)` encoded like `encodeURIComponent`.
pub fn path_param<T: Serialize + ?Sized>(value: &T) -> Result<String, Error> {
    opencode_api_types::call::path_param(value).map_err(Error::Transport)
}

pub use opencode_api_types::call::path_wildcard;

fn set_header(headers: &mut Vec<(String, String)>, name: String, value: String) {
    let name = name.to_ascii_lowercase();
    headers.retain(|(key, _)| *key != name);
    headers.push((name, value));
}

fn default_header(headers: &mut Vec<(String, String)>, name: &str, value: &str) {
    if !headers.iter().any(|(key, _)| key == name) {
        headers.push((name.to_owned(), value.to_owned()));
    }
}

fn encode_error(error: serde_json::Error) -> Error {
    Error::Transport(format!("encode request: {error}"))
}

async fn response_error(response: Response, declared: &[u16]) -> Error {
    let status = response.status;
    if !declared.contains(&status) {
        return Error::UnexpectedStatus { status };
    }
    let body = match json_body(response).await {
        Ok(body) => body,
        Err(error) => return error,
    };
    match from_slice(&body) {
        Ok(body) => Error::Declared(Box::new(DeclaredError::new(status, body))),
        Err(error) => Error::MalformedResponse(error.to_string()),
    }
}

async fn status_error(response: Response) -> Error {
    let json = is_content_type(&response, "application/json")
        || response.header("content-type").is_some_and(|value| value.contains("+json"));
    let status = response.status;
    if !json {
        return match non_json_status_body(response).await {
            Ok(body) => Error::Status { status, body },
            Err(error) => Error::Transport(error),
        };
    }
    let bytes = match response.bytes().await {
        Ok(bytes) => bytes,
        Err(error) => return Error::Transport(error),
    };
    let declared = json
        .then(|| from_slice(&bytes).ok())
        .flatten()
        .map(|body| DeclaredError::new(status, body))
        .filter(|declared| declared.tag.is_some() || declared.message.is_some());
    if let Some(declared) = declared {
        return Error::Declared(Box::new(declared));
    }
    Error::Status { status, body: status_body(&bytes) }
}

fn status_body(bytes: &[u8]) -> String {
    const LIMIT: usize = 200;
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim();
    match text.char_indices().nth(LIMIT) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}


/// Keep the original small-body path. Large non-JSON bodies only need their trimmed preview;
/// still drain the source, including any transport error after the visible prefix.
async fn non_json_status_body(mut response: Response) -> Result<String, String> {
    use futures_util::StreamExt;
    let mut bytes = Vec::new();
    let mut preview = None;
    while let Some(chunk) = response.body.next().await {
        let chunk = chunk?;
        if let Some(preview) = &mut preview {
            StatusPreview::feed(preview, &chunk);
        } else if chunk.len() > (64 * 1024usize).saturating_sub(bytes.len()) {
            let mut next = StatusPreview::default();
            next.feed(&bytes);
            bytes = Vec::new();
            next.feed(&chunk);
            preview = Some(next);
        } else {
            bytes.extend_from_slice(&chunk);
        }
    }
    Ok(preview.map_or_else(|| status_body(&bytes), StatusPreview::finish))
}

#[derive(Default)]
struct StatusPreview {
    prefix: String,
    chars: usize,
    visible: usize,
    long: bool,
    pending: [u8; 3],
    pending_len: usize,
}

impl StatusPreview {
    fn feed(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(4096) {
            if self.long {
                return;
            }
            if self.pending_len == 0 {
                self.decode(chunk);
            } else {
                // UTF-8 can have at most three unfinished bytes at a chunk end.
                let mut block = [0; 4099];
                let len = self.pending_len + chunk.len();
                block[..self.pending_len].copy_from_slice(&self.pending[..self.pending_len]);
                block[self.pending_len..len].copy_from_slice(chunk);
                self.pending_len = 0;
                self.decode(&block[..len]);
            }
        }
    }

    fn decode(&mut self, mut rest: &[u8]) {
        loop {
            match std::str::from_utf8(rest) {
                Ok(text) => {
                    self.text(text);
                    break;
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    self.text(std::str::from_utf8(&rest[..valid]).expect("valid UTF-8 prefix"));
                    if self.long {
                        return;
                    }
                    rest = &rest[valid..];
                    if let Some(len) = error.error_len() {
                        self.text("�");
                        rest = &rest[len..];
                    } else {
                        self.pending_len = rest.len();
                        self.pending[..rest.len()].copy_from_slice(rest);
                        break;
                    }
                }
            }
            if self.long {
                return;
            }
        }
    }

    fn text(&mut self, text: &str) {
        // Long ASCII whitespace needs no scalar decoding before the first
        // visible character or after the 200-character prefix is complete.
        if (self.chars == 0 || self.chars == 200)
            && text.len() >= 64
            && text.as_bytes().chunks(64).all(|chunk| {
                chunk.iter().fold(true, |plain, &byte| plain & (byte == b' ' || (b'\t'..=b'\r').contains(&byte)))
            })
        {
            return;
        }
        for ch in text.chars() {
            if self.chars == 0 && ch.is_whitespace() {
                continue;
            }
            if self.chars < 200 {
                self.chars += 1;
                self.prefix.push(ch);
                if !ch.is_whitespace() {
                    self.visible = self.prefix.len();
                }
            } else if !ch.is_whitespace() {
                self.long = true;
                return;
            }
        }
    }

    fn finish(mut self) -> String {
        if !self.long && self.pending_len != 0 {
            self.text("�");
        }
        if self.long {
            self.prefix.push('…');
        } else {
            self.prefix.truncate(self.visible);
        }
        self.prefix
    }
}

/// The body of a JSON response: checks the content type and rejects an empty body, as `json` does in
/// TypeScript.
async fn json_body(response: Response) -> Result<Bytes, Error> {
    let content_type = response.header("content-type").map(str::to_owned);
    if !is_content_type(&response, "application/json")
        && !content_type.as_deref().is_some_and(|value| value.contains("+json"))
    {
        return Err(Error::UnsupportedContentType(content_type));
    }
    let bytes = response.transient_bytes().await.map_err(Error::Transport)?;
    if bytes.is_empty() {
        return Err(Error::MalformedResponse("empty body".to_owned()));
    }
    Ok(bytes)
}

/// `serde_json::from_slice`, reading a lone surrogate escape as `JSON.parse` does, as far as Rust strings allow.
fn from_slice<T: DeserializeOwned>(bytes: &[u8]) -> serde_json::Result<T> {
    serde_json::from_slice(bytes)
        .or_else(|error| well_formed(bytes).map_or(Err(error), |bytes| serde_json::from_slice(&bytes)))
}

fn is_content_type(response: &Response, expected: &str) -> bool {
    response
        .header("content-type")
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case(expected))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Expected: a path that resolves to another origin is refused before credentials are added, in both credential
    // modes, while a path on the server, its prefix kept, still prepares.
    #[test]
    fn a_request_stays_on_the_configured_origin() {
        let base = Client::new("https://server.invalid:4096/base").unwrap();
        let credentials = [
            Auth::Basic { username: "opencode".into(), password: "secret".into() },
            Auth::Query { username: "opencode".into(), password: "secret".into() },
        ];
        for auth in credentials {
            let client = base.clone().auth(auth);
            for path in [
                "/https://outside.invalid/x",
                "/http://server.invalid:4096/x",
                "/\\\\outside.invalid/x",
                "/ //outside.invalid/x",
            ] {
                let error = client.prepare(Call::new("GET", path.to_owned(), 200, &[])).unwrap_err();
                assert!(matches!(error, Error::Transport(_)), "{path}: {error:?}");
            }
            for (path, url) in [("/api/x", "/base/api/x"), ("//outside.invalid/x", "/base/outside.invalid/x")] {
                let request = client.prepare(Call::new("GET", path.to_owned(), 200, &[])).unwrap();
                assert_eq!(request.url.path(), url);
            }
        }
    }
    #[test]
    fn owned_inline_prompt_preserves_generated_request_bytes_and_fields() {
        use crate::generated::{PromptInputFileAttachment, PromptFileSource, SessionID, SessionPromptInput};
        let client = Client::new("http://127.0.0.1:4096/base").unwrap();
        let uri = format!("data:image/png;base64,{}", "a".repeat(131_072));
        for files in [
            None,
            Some(vec![]),
            Some(vec![PromptInputFileAttachment { uri: uri.clone(), ..Default::default() }]),
            Some(vec![
                PromptInputFileAttachment { uri: "file:///a".into(), ..Default::default() },
                PromptInputFileAttachment {
                    uri: uri.clone(),
                    source: Some(PromptFileSource::Unknown(serde_json::json!({"type":"future","value":42}))),
                    name: Some("é\n".into()),
                    ..Default::default()
                },
                PromptInputFileAttachment { uri: uri.clone(), description: Some("🧭".into()), ..Default::default() },
            ]),
        ] {
            let input = SessionPromptInput {
                session_id: SessionID("ses_é".into()),
                id: Some(None),
                text: "text\n\"🧭".into(),
                files,
                resume: Some(Some(false)),
                ..Default::default()
            };
            let old = Client::session_prompt_call(&input).unwrap();
            let new = owned_inline_prompt_call(input).unwrap();
            assert_eq!(old.success_status, new.success_status);
            assert_eq!(old.declared_statuses, new.declared_statuses);
            let old = client.prepare(old).unwrap();
            let new = client.prepare(new).unwrap();
            assert_eq!(old.method, new.method);
            assert_eq!(old.url, new.url);
            assert_eq!(old.headers, new.headers);
            assert_eq!(old.body, new.body);
        }
    }

}
