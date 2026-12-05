use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, TimeDelta, Utc};
use evernote::errors::{EDAMSystemException, EDAMUserException};
use evernote::note_store::{NoteStoreSyncClient, TNoteStoreSyncClient};
use evernote::types::{self, NoteAttributes, ResourceAttributes};
use evernote::user_store::{
    EDAM_VERSION_MAJOR, EDAM_VERSION_MINOR, TUserStoreSyncClient, UserStoreSyncClient,
};
use reqwest::blocking::Client as ReqwestClient;
use thrift::protocol::{TBinaryInputProtocol, TBinaryOutputProtocol};
use thrift::transport::{ReadHalf, TIoChannel, WriteHalf};

use crate::CLIENT_NAME;
use crate::image::DownloadedImage;
use crate::retry::retry_after;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

type InputProtocol<C> = TBinaryInputProtocol<ReadHalf<ThriftHttpChannel<C>>>;
type OutputProtocol<C> = TBinaryOutputProtocol<WriteHalf<ThriftHttpChannel<C>>>;

/// Minimal HTTP abstraction used by the Evernote Thrift transport.
///
/// The production implementation uses blocking reqwest; tests can provide a fake
/// client without opening sockets.
pub trait ThriftHttpClient: Clone + Send + Sync + 'static {
    fn post_thrift(&self, url: &str, body: Vec<u8>) -> Result<Vec<u8>, String>;
}

#[derive(Clone)]
pub struct ReqwestThriftHttpClient {
    client: ReqwestClient,
    // The Thrift transport converts HTTP failures into strings. Keep the
    // server's deadline available to the caller of this lookup.
    retry_at: Arc<Mutex<Option<DateTime<Utc>>>>,
}

impl ReqwestThriftHttpClient {
    pub fn new() -> Result<Self> {
        let client = ReqwestClient::builder()
            .user_agent(CLIENT_NAME)
            .timeout(REQUEST_TIMEOUT)
            .pool_max_idle_per_host(2)
            .build()
            .context("failed to build Evernote HTTP client")?;
        Ok(Self {
            client,
            retry_at: Arc::default(),
        })
    }
}

impl ThriftHttpClient for ReqwestThriftHttpClient {
    fn post_thrift(&self, url: &str, body: Vec<u8>) -> Result<Vec<u8>, String> {
        let response = self
            .client
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/x-thrift")
            .body(body)
            .send()
            .map_err(|error| format!("Evernote request failed: {}", error.without_url()))?;
        if let Err(error) = response.error_for_status_ref() {
            *self
                .retry_at
                .lock()
                .map_err(|_| "Evernote retry time unavailable")? =
                retry_after(response.headers(), SystemTime::now());
            return Err(format!(
                "Evernote returned an HTTP error: {}",
                error.without_url()
            ));
        }

        response
            .bytes()
            .map(|bytes| bytes.to_vec())
            .map_err(|error| format!("failed to read Evernote response: {error}"))
    }
}

/// Resume the failing read without rechecking a protocol version already accepted in this run.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum UserStoreMethod {
    CheckVersion,
    GetUserUrls,
}

impl UserStoreMethod {
    fn name(self) -> &'static str {
        match self {
            Self::CheckVersion => "checkVersion",
            Self::GetUserUrls => "getUserUrls",
        }
    }
}

/// Result of a read-only UserStore check. Only a successful lookup enables note writes.
pub enum UserStoreLookup {
    Found(String),
    Retry {
        method: UserStoreMethod,
        reason: String,
        retry_at: Option<DateTime<Utc>>,
    },
}

/// Resolve this account's NoteStore endpoint once per sync using a fresh Thrift session.
pub fn lookup_note_store_url(
    user_store_url: String,
    token: String,
    start_at: UserStoreMethod,
) -> Result<UserStoreLookup> {
    let http = ReqwestThriftHttpClient::new()?;
    let (input, output) = thrift_protocols(user_store_url, http.clone())?;
    let mut client = UserStoreSyncClient::new(input, output);
    if start_at == UserStoreMethod::CheckVersion {
        match client.check_version(
            CLIENT_NAME.to_string(),
            EDAM_VERSION_MAJOR,
            EDAM_VERSION_MINOR,
        ) {
            Ok(true) => (),
            Ok(false) => anyhow::bail!("Evernote EDAM protocol version is not supported"),
            Err(error) => return Ok(lookup_failure(UserStoreMethod::CheckVersion, error, &http)),
        }
    }
    let urls = match client.get_user_urls(token) {
        Ok(urls) => urls,
        Err(error) => return Ok(lookup_failure(UserStoreMethod::GetUserUrls, error, &http)),
    };
    match urls.note_store_url.filter(|url| !url.trim().is_empty()) {
        Some(url) => Ok(UserStoreLookup::Found(url)),
        None => Ok(UserStoreLookup::Retry {
            method: UserStoreMethod::GetUserUrls,
            reason: "getUserUrls returned an empty NoteStore URL".into(),
            retry_at: None,
        }),
    }
}

/// Extract EDAM error codes and rate limits without logging tokens or exception parameters.
fn lookup_failure(
    method: UserStoreMethod,
    error: thrift::Error,
    http: &ReqwestThriftHttpClient,
) -> UserStoreLookup {
    let name = method.name();
    let mut retry_at = http.retry_at.lock().ok().and_then(|guard| *guard);
    let mut reason = format!("{name}: {error}");
    if let thrift::Error::User(cause) = error {
        if let Some(exception) = cause.downcast_ref::<EDAMUserException>() {
            reason = format!(
                "{name}: EDAMUserException (code {})",
                exception.error_code.0
            );
        } else if let Some(exception) = cause.downcast_ref::<EDAMSystemException>() {
            reason = format!(
                "{name}: EDAMSystemException (code {})",
                exception.error_code.0
            );
            if let Some(seconds) = exception.rate_limit_duration.filter(|seconds| *seconds > 0) {
                retry_at = retry_at.max(Some(Utc::now() + TimeDelta::seconds(i64::from(seconds))));
            }
        }
    }
    UserStoreLookup::Retry {
        method,
        reason,
        retry_at,
    }
}

/// Pair the binary protocols over one request/response channel for either Evernote store.
fn thrift_protocols<C: ThriftHttpClient>(
    endpoint: String,
    http: C,
) -> Result<(InputProtocol<C>, OutputProtocol<C>)> {
    let (read, write) = ThriftHttpChannel::new(endpoint, http)
        .split()
        .context("failed to initialize Evernote transport")?;
    Ok((
        TBinaryInputProtocol::new(read, true),
        TBinaryOutputProtocol::new(write, true),
    ))
}

#[derive(Clone)]
pub struct EvernoteClient<C = ReqwestThriftHttpClient>
where
    C: ThriftHttpClient,
{
    token: String,
    note_store_url: String,
    notebook_guid: Arc<Mutex<Option<String>>>,
    notebook_name: Option<String>,
    tags: Vec<String>,
    http: C,
}

impl EvernoteClient<ReqwestThriftHttpClient> {
    pub fn new(
        token: impl Into<String>,
        note_store_url: String,
        notebook_guid: Option<String>,
        notebook_name: Option<String>,
        tags: Vec<String>,
    ) -> Result<Self> {
        Ok(Self::with_http_client(
            token,
            note_store_url,
            notebook_guid,
            notebook_name,
            tags,
            ReqwestThriftHttpClient::new()?,
        ))
    }
}

impl<C> EvernoteClient<C>
where
    C: ThriftHttpClient,
{
    pub fn with_http_client(
        token: impl Into<String>,
        note_store_url: String,
        notebook_guid: Option<String>,
        notebook_name: Option<String>,
        tags: Vec<String>,
        http: C,
    ) -> Self {
        Self {
            token: token.into(),
            note_store_url,
            notebook_guid: Arc::new(Mutex::new(notebook_guid)),
            notebook_name,
            tags,
            http,
        }
    }

    pub fn create_pin_note(
        &self,
        title: String,
        content: String,
        image: Option<&DownloadedImage>,
        source_url: String,
    ) -> Result<String> {
        // Evernote accepts either no notebook GUID, which means the default
        // notebook, or an explicit target notebook GUID.
        let notebook_guid = self.target_notebook_guid()?;
        let mut client = self.note_store_client()?;
        let resources = image
            .map(|image| vec![image_resource(image)])
            .filter(|v| !v.is_empty());
        let note = types::Note {
            title: Some(title),
            content: Some(content),
            notebook_guid,
            resources,
            attributes: Some(NoteAttributes {
                source: Some("pinterest".to_string()),
                source_u_r_l: Some(source_url),
                source_application: Some(CLIENT_NAME.to_string()),
                ..NoteAttributes::default()
            }),
            tag_names: Some(self.tags.clone()),
            ..types::Note::default()
        };

        let created = client
            .create_note(self.token.clone(), note)
            .map_err(|error| anyhow!("Evernote API error: {error}"))?;

        created
            .guid
            .context("Evernote did not return a GUID for the created note")
    }

    fn target_notebook_guid(&self) -> Result<Option<String>> {
        if let Some(guid) = self
            .notebook_guid
            .lock()
            .map_err(|_| anyhow!("Evernote notebook GUID cache is poisoned"))?
            .clone()
        {
            return Ok(Some(guid));
        }

        let Some(notebook_name) = self.notebook_name.as_deref() else {
            return Ok(None);
        };
        let wanted = normalize_notebook_name(notebook_name);
        if wanted.is_empty() {
            return Ok(None);
        }

        // Evernote's createNote endpoint needs a GUID, not a notebook name.
        // Resolve names lazily so users can configure the friendlier name in CI.
        let mut client = self.note_store_client()?;
        let notebooks = client
            .list_notebooks(self.token.clone())
            .map_err(|error| anyhow!("Evernote API error while listing notebooks: {error}"))?;

        let mut matches = notebooks
            .into_iter()
            .filter(|notebook| {
                notebook
                    .name
                    .as_deref()
                    .is_some_and(|name| normalize_notebook_name(name) == wanted)
            })
            .collect::<Vec<_>>();

        match matches.len() {
            0 => Err(anyhow!(
                "Evernote notebook named {notebook_name:?} was not found"
            )),
            1 => {
                let guid = matches
                    .pop()
                    .and_then(|notebook| notebook.guid)
                    .filter(|guid| !guid.trim().is_empty())
                    .ok_or_else(|| {
                        anyhow!("Evernote notebook named {notebook_name:?} has no GUID")
                    })?;
                *self
                    .notebook_guid
                    .lock()
                    .map_err(|_| anyhow!("Evernote notebook GUID cache is poisoned"))? =
                    Some(guid.clone());
                Ok(Some(guid))
            }
            count => Err(anyhow!(
                "Evernote notebook name {notebook_name:?} matched {count} notebooks; use EVERNOTE_NOTEBOOK_GUID instead"
            )),
        }
    }

    fn note_store_client(
        &self,
    ) -> Result<NoteStoreSyncClient<InputProtocol<C>, OutputProtocol<C>>> {
        let (input, output) = thrift_protocols(self.note_store_url.clone(), self.http.clone())?;
        Ok(NoteStoreSyncClient::new(input, output))
    }
}

fn normalize_notebook_name(name: &str) -> String {
    name.trim().to_lowercase()
}

fn image_resource(image: &DownloadedImage) -> types::Resource {
    // Evernote identifies embedded resources by the MD5 body hash referenced from
    // ENML's <en-media> tag, so the same hash must be sent with the resource data.
    types::Resource {
        data: Some(types::Data {
            body_hash: Some(image.hash.clone()),
            size: Some(image.bytes.len().min(i32::MAX as usize) as i32),
            body: Some(image.bytes.clone()),
        }),
        mime: Some(image.mime_type.clone()),
        active: Some(true),
        attributes: Some(ResourceAttributes {
            source_u_r_l: Some(image.source_url.clone()),
            file_name: Some(image.file_name.clone()),
            attachment: Some(false),
            ..ResourceAttributes::default()
        }),
        ..types::Resource::default()
    }
}

#[derive(Clone)]
struct ThriftHttpChannel<C>
where
    C: ThriftHttpClient,
{
    endpoint: String,
    http: C,
    state: Arc<Mutex<ThriftHttpState>>,
}

#[derive(Default)]
struct ThriftHttpState {
    read_bytes: Vec<u8>,
    read_pos: usize,
    write_bytes: Vec<u8>,
}

// The thrift crate expects an io::Read + io::Write transport. Each `flush` sends
// the accumulated Thrift request body over HTTP, then stores the response bytes for
// the paired reader.
impl<C> ThriftHttpChannel<C>
where
    C: ThriftHttpClient,
{
    fn new(endpoint: String, http: C) -> Self {
        Self {
            endpoint,
            http,
            state: Arc::new(Mutex::new(ThriftHttpState::default())),
        }
    }
}

impl<C> TIoChannel for ThriftHttpChannel<C>
where
    C: ThriftHttpClient,
{
    fn split(self) -> thrift::Result<(ReadHalf<Self>, WriteHalf<Self>)>
    where
        Self: Sized,
    {
        Ok((ReadHalf::new(self.clone()), WriteHalf::new(self)))
    }
}

impl<C> Read for ThriftHttpChannel<C>
where
    C: ThriftHttpClient,
{
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("Evernote transport state is poisoned"))?;
        let remaining = state.read_bytes.len().saturating_sub(state.read_pos);
        let read_len = remaining.min(buf.len());
        if read_len == 0 {
            return Ok(0);
        }

        let start = state.read_pos;
        let end = start + read_len;
        buf[..read_len].copy_from_slice(&state.read_bytes[start..end]);
        state.read_pos = end;
        Ok(read_len)
    }
}

impl<C> Write for ThriftHttpChannel<C>
where
    C: ThriftHttpClient,
{
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("Evernote transport state is poisoned"))?;
        state.write_bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let request_body = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| io::Error::other("Evernote transport state is poisoned"))?;
            std::mem::take(&mut state.write_bytes)
        };

        let response_body = self
            .http
            .post_thrift(&self.endpoint, request_body)
            .map_err(io::Error::other)?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("Evernote transport state is poisoned"))?;
        state.read_bytes = response_body;
        state.read_pos = 0;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[derive(Clone)]
    struct FakeThriftHttpClient {
        calls: Arc<Mutex<Vec<(String, Vec<u8>)>>>,
        response: Vec<u8>,
    }

    impl ThriftHttpClient for FakeThriftHttpClient {
        fn post_thrift(&self, url: &str, body: Vec<u8>) -> Result<Vec<u8>, String> {
            self.calls
                .lock()
                .expect("calls lock")
                .push((url.to_string(), body));
            Ok(self.response.clone())
        }
    }

    #[test]
    fn normalizes_notebook_names_for_lookup() {
        assert_eq!(normalize_notebook_name(" Pinterest "), "pinterest");
        assert_eq!(normalize_notebook_name("PiNtErEsT"), "pinterest");
    }

    #[test]
    fn thrift_http_channel_flushes_request_and_reads_response() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let http = FakeThriftHttpClient {
            calls: calls.clone(),
            response: b"response-body".to_vec(),
        };
        let mut channel = ThriftHttpChannel::new("https://evernote.example/edam".to_string(), http);

        channel.write_all(b"request-body").expect("write request");
        channel.flush().expect("flush request");

        let calls = calls.lock().expect("calls lock");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "https://evernote.example/edam");
        assert_eq!(calls[0].1, b"request-body");
        drop(calls);

        let mut first = [0_u8; 8];
        let read = channel.read(&mut first).expect("read first chunk");
        assert_eq!(read, 8);
        assert_eq!(&first, b"response");

        let mut second = Vec::new();
        channel
            .read_to_end(&mut second)
            .expect("read remaining response");
        assert_eq!(second, b"-body");
    }

    #[test]
    fn image_resource_uses_downloaded_image_metadata() {
        let image = DownloadedImage {
            source_url: "https://i.pinimg.com/example.jpg".to_string(),
            bytes: vec![1, 2, 3, 4],
            mime_type: "image/jpeg".to_string(),
            hash: vec![0xaa, 0xbb],
            hash_hex: "aabb".to_string(),
            file_name: "example.jpg".to_string(),
        };

        let resource = image_resource(&image);

        let data = resource.data.expect("resource data");
        assert_eq!(data.body_hash.as_deref(), Some(&[0xaa, 0xbb][..]));
        assert_eq!(data.size, Some(4));
        assert_eq!(data.body.as_deref(), Some(&[1, 2, 3, 4][..]));
        assert_eq!(resource.mime.as_deref(), Some("image/jpeg"));
        assert_eq!(resource.active, Some(true));
        let attributes = resource.attributes.expect("resource attributes");
        assert_eq!(
            attributes.source_u_r_l.as_deref(),
            Some("https://i.pinimg.com/example.jpg")
        );
        assert_eq!(attributes.file_name.as_deref(), Some("example.jpg"));
        assert_eq!(attributes.attachment, Some(false));
    }
}
