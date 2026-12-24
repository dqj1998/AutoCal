use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

pub(crate) type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Event {
    pub id: String,
    #[serde(default)]
    pub etag: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub start: EventTime,
    #[serde(default)]
    pub organizer: Identity,
    #[serde(default)]
    pub creator: Identity,
    #[serde(default)]
    pub attendees: Vec<Value>,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
    #[serde(default)]
    pub private_copy: bool,
    #[serde(default = "default_type")]
    pub event_type: String,
    #[serde(default)]
    pub extended_properties: Properties,
    /// Keep every Calendar field AutoCal does not model (end, recurrence,
    /// location, reminders, ...) so fixture round-trips and backups are lossless.
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, Value>,
}

fn default_type() -> String {
    "default".into()
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Attachment {
    #[serde(default)]
    pub file_url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub mime_type: String,
    #[serde(default)]
    pub file_id: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EventTime {
    pub date_time: Option<String>,
    pub date: Option<String>,
    pub time_zone: Option<String>,
}

impl EventTime {
    pub(crate) fn milliseconds(&self) -> Result<i64> {
        if self.date.is_some() {
            return Err("all_day_unsupported".into());
        }
        let value = self.date_time.as_ref().ok_or("missing_start")?;
        if let Ok(date) = DateTime::parse_from_rfc3339(value) {
            return Ok(date.timestamp_millis());
        }
        let zone: chrono_tz::Tz = self
            .time_zone
            .as_ref()
            .ok_or("start_requires_offset_or_timezone")?
            .parse()
            .map_err(|_| "invalid_timezone")?;
        let local = NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f")
            .map_err(|_| "invalid_start")?;
        zone.from_local_datetime(&local)
            .single()
            .map(|date| date.timestamp_millis())
            .ok_or_else(|| "ambiguous_or_nonexistent_local_start".into())
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub(crate) struct Identity {
    #[serde(default)]
    pub email: String,
    #[serde(default, rename = "self")]
    pub is_self: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub(crate) struct Properties {
    #[serde(default)]
    pub private: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Page {
    #[serde(default)]
    pub items: Vec<Event>,
    pub next_page_token: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub(crate) struct AccessRule {
    pub role: String,
    pub scope: AccessScope,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub(crate) struct AccessScope {
    #[serde(rename = "type")]
    pub kind: String,
    pub value: Option<String>,
}

#[derive(Debug)]
pub(crate) enum PatchError {
    Conflict,
    Rejected(u16),
    Unknown,
}

pub(crate) trait Calendar {
    async fn access(&self, calendar: &str) -> Result<Vec<AccessRule>>;
    async fn list(
        &self,
        calendar: &str,
        lower_ms: i64,
        upper_ms: i64,
        page: Option<&str>,
    ) -> Result<Page>;
    async fn get(&self, calendar: &str, id: &str) -> Result<Event>;
    async fn claim(
        &self,
        calendar: &str,
        event: &Event,
        properties: BTreeMap<String, String>,
        description: &str,
    ) -> std::result::Result<(), PatchError>;
    async fn result(
        &self,
        calendar: &str,
        _event: &Event,
        _description: &str,
        _properties: BTreeMap<String, String>,
        _end: Option<Value>,
    ) -> std::result::Result<(), PatchError> {
        let _ = calendar;
        Err(PatchError::Rejected(501))
    }
    /// Open-ended future listing used only by read-only backups. It never
    /// supplies a syncToken and never mixes one with time bounds.
    async fn list_upcoming(
        &self,
        calendar: &str,
        lower_ms: i64,
        page: Option<&str>,
    ) -> Result<Page> {
        self.list(calendar, lower_ms, 253_402_300_799_000, page)
            .await
    }
    /// Distinguishes a definitely absent event (404) from an unknown read
    /// error. Restore aborts on the latter and never treats it as missing.
    async fn lookup(&self, calendar: &str, id: &str) -> Result<Option<Event>> {
        match self.get(calendar, id).await {
            Ok(event) => Ok(Some(event)),
            Err(error)
                if error == "calendar_http_404"
                    || error == "event_not_found"
                    || error == "missing"
                    || error == "synthetic_event_missing" =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
    /// Creates one event with a caller-supplied id so a lost response can be
    /// reconciled by GET instead of blindly inserting a duplicate.
    async fn insert(
        &self,
        calendar: &str,
        _event: &Value,
    ) -> std::result::Result<Event, PatchError> {
        let _ = calendar;
        Err(PatchError::Rejected(501))
    }
}

pub(crate) struct GoogleCalendar {
    client: reqwest::Client,
    base: reqwest::Url,
    drive: reqwest::Url,
    token: String,
}

impl GoogleCalendar {
    pub(crate) async fn insert_acceptance(&self, calendar: &str, event: &Value) -> Result<Event> {
        if event["extendedProperties"]["private"]["autocal.acceptance"] != "non-executing" {
            return Err("only_nonexecuting_acceptance_insert_supported".into());
        }
        serde_json::from_value(
            self.json(
                self.client
                    .post(self.url(calendar, &["events"])?)
                    .query(&[("sendUpdates", "none")])
                    .json(event),
            )
            .await?,
        )
        .map_err(|_| "acceptance_insert_response_unknown_no_retry".into())
    }
    pub(crate) fn new(token: String) -> Result<Self> {
        if token.trim().is_empty() || token.len() > 16_384 || token.contains(['\r', '\n']) {
            return Err("invalid_access_token".into());
        }
        Ok(Self {
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .no_proxy()
                .timeout(Duration::from_secs(15))
                .build()
                .map_err(|_| "calendar_client_unavailable")?,
            base: reqwest::Url::parse("https://www.googleapis.com/calendar/v3/").unwrap(),
            drive: reqwest::Url::parse("https://www.googleapis.com/drive/v3/").unwrap(),
            token,
        })
    }

    fn url(&self, calendar: &str, suffix: &[&str]) -> Result<reqwest::Url> {
        if calendar.trim().is_empty()
            || calendar.len() > 1024
            || calendar.chars().any(char::is_control)
        {
            return Err("invalid_calendar_id".into());
        }
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|_| "invalid_calendar_origin")?
            .pop_if_empty()
            .extend(["calendars", calendar])
            .extend(suffix);
        Ok(url)
    }

    pub(crate) async fn download_attachment(
        &self,
        attachment: &Attachment,
        destination: &Path,
    ) -> Result<u64> {
        let file_id = attachment.file_id.trim();
        if file_id.is_empty()
            || file_id.len() > 256
            || !file_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err("attachment_file_id_invalid".into());
        }
        let mut url = self.drive.clone();
        url.path_segments_mut()
            .map_err(|_| "invalid_drive_origin")?
            .pop_if_empty()
            .extend(["files", file_id]);
        url.query_pairs_mut()
            .append_pair("alt", "media")
            .append_pair("supportsAllDrives", "true");
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .timeout(Duration::from_secs(300))
            .build()
            .map_err(|_| "attachment_client_unavailable")?;
        let mut response = client
            .get(url)
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|_| "attachment_request_unknown")?;
        match response.status().as_u16() {
            200 => {}
            401 | 403 => return Err("attachment_drive_scope_or_permission_denied".into()),
            404 => return Err("attachment_not_found".into()),
            429 => return Err("attachment_rate_limited".into()),
            code => return Err(format!("attachment_http_{code}")),
        }
        if response
            .content_length()
            .is_some_and(|length| length > crate::attachments::MAX_ATTACHMENT_BYTES as u64)
        {
            return Err("attachment_too_large".into());
        }
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(destination)
            .map_err(|_| "attachment_write_failed")?;
        let mut file = tokio::fs::File::from_std(file);
        let mut total = 0_u64;
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    total = total.saturating_add(chunk.len() as u64);
                    if total > crate::attachments::MAX_ATTACHMENT_BYTES as u64 {
                        drop(file);
                        let _ = tokio::fs::remove_file(destination).await;
                        return Err("attachment_too_large".into());
                    }
                    file.write_all(&chunk)
                        .await
                        .map_err(|_| "attachment_write_failed")?;
                }
                Ok(None) => break,
                Err(_) => {
                    drop(file);
                    let _ = tokio::fs::remove_file(destination).await;
                    return Err("attachment_body_unknown".into());
                }
            }
        }
        file.sync_all()
            .await
            .map_err(|_| "attachment_sync_failed")?;
        Ok(total)
    }

    pub(crate) async fn list_upcoming_raw(
        &self,
        calendar: &str,
        lower_ms: i64,
        page: Option<&str>,
    ) -> Result<Page> {
        // Keep pages small enough that one response stays under the 8 MiB
        // read_json cap even with full descriptions and recurring expansion.
        let mut request = self.client.get(self.url(calendar, &["events"])?).query(&[
            ("singleEvents", "true"),
            ("showDeleted", "false"),
            ("maxResults", "250"),
            ("timeMin", &timestamp(lower_ms)?),
        ]);
        if let Some(page) = page {
            request = request.query(&[("pageToken", page)]);
        }
        serde_json::from_value(self.json(request).await?).map_err(|_| "invalid_events_page".into())
    }

    pub(crate) async fn lookup_raw(&self, calendar: &str, id: &str) -> Result<Option<Event>> {
        let response = self
            .client
            .get(self.url(calendar, &["events", id])?)
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|_| "calendar_response_unknown")?;
        if response.status().as_u16() == 404 {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(format!("calendar_http_{}", response.status().as_u16()));
        }
        let value = read_json(response).await?;
        let event: Event = serde_json::from_value(value).map_err(|_| "invalid_event_response")?;
        if event.id != id || event.etag.is_empty() {
            return Err("event_identity_or_etag_mismatch".into());
        }
        Ok(Some(event))
    }

    pub(crate) async fn insert_event(
        &self,
        calendar: &str,
        event: &Value,
    ) -> std::result::Result<Event, PatchError> {
        let response = self
            .client
            .post(
                self.url(calendar, &["events"])
                    .map_err(|_| PatchError::Unknown)?,
            )
            .bearer_auth(&self.token)
            .query(&[("sendUpdates", "none")])
            .json(event)
            .send()
            .await
            .map_err(|_| PatchError::Unknown)?;
        match response.status().as_u16() {
            200..=299 => {
                let value = read_json(response).await.map_err(|_| PatchError::Unknown)?;
                let created: Event =
                    serde_json::from_value(value).map_err(|_| PatchError::Unknown)?;
                if created.id.is_empty() || created.etag.is_empty() {
                    return Err(PatchError::Unknown);
                }
                Ok(created)
            }
            409 | 412 => Err(PatchError::Conflict),
            code @ (400 | 401 | 403 | 404 | 410 | 429) => Err(PatchError::Rejected(code)),
            _ => Err(PatchError::Unknown),
        }
    }

    async fn json(&self, request: reqwest::RequestBuilder) -> Result<Value> {
        let response = request
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|_| "calendar_response_unknown")?;
        if !response.status().is_success() {
            return Err(format!("calendar_http_{}", response.status().as_u16()));
        }
        read_json(response).await
    }
}

async fn read_json(response: reqwest::Response) -> Result<Value> {
    let mut response = response;
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "calendar_body_unknown")?
    {
        if bytes.len() + chunk.len() > 8 * 1024 * 1024 {
            return Err("calendar_response_too_large".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| "invalid_calendar_json".into())
}

fn timestamp(ms: i64) -> Result<String> {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .map(|date| date.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .ok_or_else(|| "timestamp_out_of_range".into())
}

impl Calendar for GoogleCalendar {
    async fn result(
        &self,
        calendar: &str,
        event: &Event,
        description: &str,
        properties: BTreeMap<String, String>,
        end: Option<Value>,
    ) -> std::result::Result<(), PatchError> {
        let mut body =
            json!({"description":description, "extendedProperties":{"private":properties}});
        if let Some(end) = end {
            body["end"] = end;
        }
        let response = self
            .client
            .patch(
                self.url(calendar, &["events", &event.id])
                    .map_err(|_| PatchError::Unknown)?,
            )
            .bearer_auth(&self.token)
            .header(reqwest::header::IF_MATCH, &event.etag)
            .query(&[("sendUpdates", "none")])
            .json(&body)
            .send()
            .await
            .map_err(|_| PatchError::Unknown)?;
        match response.status().as_u16() {
            200..=299 => Ok(()),
            412 => Err(PatchError::Conflict),
            code @ (400 | 401 | 403 | 404 | 410 | 429) => Err(PatchError::Rejected(code)),
            _ => Err(PatchError::Unknown),
        }
    }
    async fn access(&self, calendar: &str) -> Result<Vec<AccessRule>> {
        let mut rules = Vec::new();
        let mut page: Option<String> = None;
        let mut seen = std::collections::BTreeSet::new();
        loop {
            let mut request = self
                .client
                .get(self.url(calendar, &["acl"])?)
                .query(&[("maxResults", "250")]);
            if let Some(page) = &page {
                request = request.query(&[("pageToken", page)]);
            }
            let result = self.json(request).await?;
            let items: Vec<AccessRule> = serde_json::from_value(result["items"].clone())
                .map_err(|_| "invalid_acl_response")?;
            rules.extend(items);
            page = result["nextPageToken"].as_str().map(str::to_owned);
            match &page {
                None => return Ok(rules),
                Some(token) if !seen.insert(token.clone()) || seen.len() > 1000 => {
                    return Err("invalid_acl_pagination".into());
                }
                _ => {}
            }
        }
    }

    async fn list_upcoming(
        &self,
        calendar: &str,
        lower_ms: i64,
        page: Option<&str>,
    ) -> Result<Page> {
        self.list_upcoming_raw(calendar, lower_ms, page).await
    }

    async fn lookup(&self, calendar: &str, id: &str) -> Result<Option<Event>> {
        self.lookup_raw(calendar, id).await
    }

    async fn insert(
        &self,
        calendar: &str,
        event: &Value,
    ) -> std::result::Result<Event, PatchError> {
        self.insert_event(calendar, event).await
    }

    async fn list(
        &self,
        calendar: &str,
        lower_ms: i64,
        upper_ms: i64,
        page: Option<&str>,
    ) -> Result<Page> {
        let mut request = self.client.get(self.url(calendar, &["events"])?).query(&[
            ("singleEvents", "true"),
            ("showDeleted", "true"),
            ("maxResults", "250"),
            ("timeMin", &timestamp(lower_ms)?),
            ("timeMax", &timestamp(upper_ms)?),
        ]);
        if let Some(page) = page {
            request = request.query(&[("pageToken", page)]);
        }
        // Time-window discovery deliberately never supplies a syncToken.
        serde_json::from_value(self.json(request).await?).map_err(|_| "invalid_events_page".into())
    }

    async fn get(&self, calendar: &str, id: &str) -> Result<Event> {
        let event: Event = serde_json::from_value(
            self.json(self.client.get(self.url(calendar, &["events", id])?))
                .await?,
        )
        .map_err(|_| "invalid_event_response")?;
        if event.id != id || event.etag.is_empty() {
            return Err("event_identity_or_etag_mismatch".into());
        }
        Ok(event)
    }

    async fn claim(
        &self,
        calendar: &str,
        event: &Event,
        properties: BTreeMap<String, String>,
        description: &str,
    ) -> std::result::Result<(), PatchError> {
        let response = self
            .client
            .patch(
                self.url(calendar, &["events", &event.id])
                    .map_err(|_| PatchError::Unknown)?,
            )
            .bearer_auth(&self.token)
            .header(reqwest::header::IF_MATCH, &event.etag)
            .query(&[("sendUpdates", "none")])
            .json(
                &json!({"description": description, "extendedProperties": {"private": properties}}),
            )
            .send()
            .await
            .map_err(|_| PatchError::Unknown)?;
        match response.status().as_u16() {
            200..=299 => Ok(()),
            412 => Err(PatchError::Conflict),
            code @ (400 | 401 | 403 | 404 | 410 | 429) => Err(PatchError::Rejected(code)),
            _ => Err(PatchError::Unknown),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offsets_dst_and_all_day_are_not_confused() {
        let time = |value: &str| EventTime {
            date_time: Some(value.into()),
            date: None,
            time_zone: Some("America/New_York".into()),
        };
        assert_eq!(
            time("2026-03-08T03:30:00").milliseconds().unwrap(),
            time("2026-03-08T07:30:00Z").milliseconds().unwrap()
        );
        assert!(time("2026-03-08T02:30:00").milliseconds().is_err());
        assert!(time("2026-11-01T01:30:00").milliseconds().is_err());
        assert!(
            EventTime {
                date: Some("2026-01-01".into()),
                ..EventTime::default()
            }
            .milliseconds()
            .is_err()
        );
    }

    #[tokio::test]
    async fn attachment_download_uses_drive_media_and_writes_private_bytes() {
        use axum::Router;
        use axum::body::Body;
        use axum::extract::State;
        use axum::http::{StatusCode, header};
        use axum::response::Response;
        use std::sync::{Arc, Mutex};

        async fn handler(
            State(requests): State<Arc<Mutex<Vec<String>>>>,
            request: axum::extract::Request,
        ) -> Response {
            assert_eq!(
                request.headers()["authorization"],
                "Bearer synthetic-access-token"
            );
            requests.lock().unwrap().push(request.uri().to_string());
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/pdf")
                .body(Body::from("PDFDATA"))
                .unwrap()
        }

        let requests: Arc<Mutex<Vec<String>>> = Arc::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = Router::new().fallback(handler).with_state(requests.clone());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut client = GoogleCalendar::new("synthetic-access-token".into()).unwrap();
        client.drive = reqwest::Url::parse(&format!("http://{address}/drive/v3/")).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("plan.pdf");
        let attachment = Attachment {
            file_url: "https://drive.example/plan".into(),
            title: "plan.pdf".into(),
            mime_type: "application/pdf".into(),
            file_id: "abc_123".into(),
        };
        assert_eq!(
            client
                .download_attachment(&attachment, &destination)
                .await
                .unwrap(),
            7
        );
        assert_eq!(std::fs::read(&destination).unwrap(), b"PDFDATA");
        let seen = requests.lock().unwrap().clone();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].contains("/drive/v3/files/abc_123?"));
        assert!(seen[0].contains("alt=media"));
        server.abort();
    }

    #[tokio::test]
    async fn http_contract_uses_overlap_query_etag_instance_patch_and_no_ambiguous_retry() {
        use axum::Router;
        use axum::body::{Body, to_bytes};
        use axum::extract::{Request, State};
        use axum::http::StatusCode;
        use axum::response::Response;
        use std::sync::{Arc, Mutex};

        type Requests = Arc<Mutex<Vec<(String, String, Value)>>>;
        async fn handler(State(requests): State<Requests>, request: Request) -> Response {
            assert_eq!(
                request.headers()["authorization"],
                "Bearer synthetic-access-token"
            );
            let method = request.method().to_string();
            let uri = request.uri().to_string();
            let etag = request
                .headers()
                .get("if-match")
                .map(|value| value.to_str().unwrap().to_owned());
            let body = to_bytes(request.into_body(), 65536).await.unwrap();
            let body = if body.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&body).unwrap()
            };
            requests
                .lock()
                .unwrap()
                .push((method.clone(), uri.clone(), body));
            let result = if method == "PATCH" {
                assert_eq!(etag.as_deref(), Some("\"event-version\""));
                return Response::builder()
                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                    .body(Body::empty())
                    .unwrap();
            } else if uri.contains("/acl") {
                json!({"items": [{"role":"owner","scope":{"type":"user","value":"owner@example.com"}}]})
            } else if uri.contains("/events/instance") {
                json!({"id":"instance", "etag":"\"event-version\""})
            } else {
                json!({"items": [], "nextPageToken": "page-two"})
            };
            Response::builder()
                .header("content-type", "application/json")
                .body(Body::from(result.to_string()))
                .unwrap()
        }
        let requests: Requests = Arc::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = Router::new().fallback(handler).with_state(requests.clone());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut client = GoogleCalendar::new("synthetic-access-token".into()).unwrap();
        client.base = reqwest::Url::parse(&format!("http://{address}/calendar/v3/")).unwrap();
        assert_eq!(
            client
                .access("calendar/id@example.com")
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            client
                .list("calendar/id@example.com", 0, 60_000, Some("page-one"))
                .await
                .unwrap()
                .next_page_token
                .as_deref(),
            Some("page-two")
        );
        let event = client
            .get("calendar/id@example.com", "instance")
            .await
            .unwrap();
        assert!(matches!(
            client
                .claim(
                    "calendar/id@example.com",
                    &event,
                    BTreeMap::from([("autocal.run_id".into(), "run".into())]),
                    "AutoCal CLAIMED"
                )
                .await,
            Err(PatchError::Unknown)
        ));
        let observed = requests.lock().unwrap().clone();
        assert_eq!(observed.len(), 4);
        assert!(observed[1].1.contains("calendar%2Fid@example.com"));
        let query = reqwest::Url::parse(&format!("http://localhost{}", observed[1].1))
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect::<BTreeMap<_, _>>();
        assert_eq!(query["singleEvents"], "true");
        assert_eq!(query["showDeleted"], "true");
        assert_eq!(query["timeMin"], "1970-01-01T00:00:00.000Z");
        assert_eq!(query["timeMax"], "1970-01-01T00:01:00.000Z");
        assert_eq!(query["pageToken"], "page-one");
        assert!(!query.contains_key("syncToken"));
        assert!(observed[3].1.ends_with("/events/instance?sendUpdates=none"));
        assert_eq!(
            observed[3].2,
            json!({
                "description": "AutoCal CLAIMED",
                "extendedProperties":{"private":{"autocal.run_id":"run"}}
            })
        );
        server.abort();
        let _ = server.await;
    }
}
