use std::{
    fs,
    path::{Path, PathBuf},
    sync::mpsc::{self, SyncSender},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::storage;

const CONSENT_FILE: &str = "analytics.json";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const QUEUE_CAPACITY: usize = 1024;
const BATCH_CAPACITY: usize = 100;
const BATCH_INTERVAL: Duration = Duration::from_millis(250);
const SEND_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct Status {
    pub enabled: bool,
    pub available: bool,
    pub do_not_track: bool,
    pub active: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Consent {
    enabled_since: i64,
}

#[derive(Clone, Copy)]
struct Destination {
    api_key: &'static str,
    url: &'static str,
}

impl Destination {
    fn build() -> Option<Self> {
        Self::new(
            option_env!("TURBOBOOK_POSTHOG_KEY")?,
            option_env!("TURBOBOOK_POSTHOG_HOST")?,
        )
    }

    fn new(api_key: &'static str, host: &str) -> Option<Self> {
        let key = api_key.strip_prefix("phc_")?;
        if key.is_empty() || !key.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
            return None;
        }
        let url = match host {
            "https://us.i.posthog.com" | "https://us.i.posthog.com/" => {
                "https://us.i.posthog.com/batch/"
            }
            "https://eu.i.posthog.com" | "https://eu.i.posthog.com/" => {
                "https://eu.i.posthog.com/batch/"
            }
            _ => return None,
        };
        Some(Self { api_key, url })
    }
}

fn do_not_track() -> bool {
    std::env::var_os("DO_NOT_TRACK").is_some_and(|value| value == "1")
}

fn read_consent(path: &Path) -> Result<Option<Consent>> {
    storage::read_optional(path)
}

fn make_status(enabled: bool, available: bool, do_not_track: bool) -> Status {
    Status {
        enabled,
        available,
        do_not_track,
        active: enabled && available && !do_not_track,
    }
}

/// Read consent and report whether this build can send analytics.
pub fn status() -> Result<Status> {
    let path = storage::state_dir()?.join(CONSENT_FILE);
    Ok(make_status(
        read_consent(&path)?.is_some(),
        Destination::build().is_some(),
        do_not_track(),
    ))
}

/// Change consent for new sessions and revoke consent for running sessions.
pub fn set_enabled(enabled: bool) -> Result<Status> {
    set_consent(&storage::state_dir()?, enabled)?;
    status()
}

fn set_consent(dir: &Path, enabled: bool) -> Result<()> {
    let path = dir.join(CONSENT_FILE);
    if enabled {
        fs::create_dir_all(dir)?;
        if read_consent(&path)?.is_none() {
            storage::write_json(
                &path,
                &Consent {
                    enabled_since: Utc::now()
                        .timestamp_nanos_opt()
                        .context("cannot record the analytics consent time")?,
                },
            )?;
        }
    } else {
        storage::remove(&path)?;
    }
    Ok(())
}

#[derive(Clone, Copy, Serialize)]
enum Event {
    #[serde(rename = "turbobook_session_started")]
    SessionStarted,
    #[serde(rename = "turbobook_cell_succeeded")]
    CellSucceeded,
}

#[derive(Serialize)]
struct Properties {
    product: &'static str,
    app_version: &'static str,
    is_debug_build: bool,
    #[serde(rename = "$process_person_profile")]
    process_person_profile: bool,
    #[serde(rename = "$geoip_disable")]
    geoip_disable: bool,
    #[serde(rename = "$ip")]
    ip: &'static str,
}

#[derive(Serialize)]
struct Capture {
    distinct_id: String,
    event: Event,
    timestamp: String,
    properties: Properties,
}

#[derive(Serialize)]
struct Batch<'a> {
    api_key: &'static str,
    batch: &'a [Capture],
}

fn consent_matches(path: &Path, consent: Consent) -> bool {
    read_consent(path).ok().flatten() == Some(consent)
}

fn send_batches(
    events: mpsc::Receiver<Capture>,
    consent_path: PathBuf,
    consent: Consent,
    mut send: impl FnMut(&[Capture]),
) {
    let mut batch = Vec::with_capacity(BATCH_CAPACITY);
    while let Ok(event) = events.recv() {
        batch.push(event);
        let deadline = Instant::now() + BATCH_INTERVAL;
        while batch.len() < BATCH_CAPACITY {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let Ok(event) = events.recv_timeout(remaining) else {
                break;
            };
            batch.push(event);
        }
        if !consent_matches(&consent_path, consent) {
            break;
        }
        send(&batch);
        batch.clear();
    }
}

pub(crate) struct Session {
    distinct_id: String,
    events: SyncSender<Capture>,
    worker_done: mpsc::Receiver<()>,
}

impl Session {
    pub(crate) fn start() -> Option<Self> {
        let destination = Destination::build()?;
        if do_not_track() {
            return None;
        }
        let consent_path = storage::state_dir().ok()?.join(CONSENT_FILE);
        let consent = read_consent(&consent_path).ok().flatten()?;
        let (events, receiver) = mpsc::sync_channel(QUEUE_CAPACITY);
        let (worker_done_sender, worker_done) = mpsc::sync_channel(0);
        thread::Builder::new()
            .name("turbobook-analytics".into())
            .spawn(move || {
                let agent: ureq::Agent = ureq::Agent::config_builder()
                    .https_only(true)
                    .proxy(None)
                    .max_redirects(0)
                    .timeout_global(Some(SEND_TIMEOUT))
                    .user_agent("turbobook")
                    .build()
                    .into();
                send_batches(receiver, consent_path, consent, |events| {
                    let batch = Batch {
                        api_key: destination.api_key,
                        batch: events,
                    };
                    if let Ok(body) = serde_json::to_vec(&batch) {
                        let _ = agent
                            .post(destination.url)
                            .content_type("application/json")
                            .send(&body);
                    }
                });
                drop(worker_done_sender);
            })
            .ok()?;
        Some(Self::new(events, worker_done))
    }

    fn new(events: SyncSender<Capture>, worker_done: mpsc::Receiver<()>) -> Self {
        let session = Self {
            distinct_id: Uuid::new_v4().to_string(),
            events,
            worker_done,
        };
        session.capture(Event::SessionStarted);
        session
    }

    pub(crate) fn cell_succeeded(&self) {
        self.capture(Event::CellSucceeded);
    }

    pub(crate) fn flush(self) {
        drop(self.events);
        let _ = self.worker_done.recv_timeout(SEND_TIMEOUT);
    }

    fn capture(&self, event: Event) {
        let _ = self.events.try_send(Capture {
            distinct_id: self.distinct_id.clone(),
            event,
            timestamp: Utc::now().to_rfc3339(),
            properties: Properties {
                product: "turbobook",
                app_version: VERSION,
                is_debug_build: cfg!(debug_assertions),
                process_person_profile: false,
                geoip_disable: true,
                ip: "0.0.0.0",
            },
        });
    }
}

#[cfg(test)]
pub(crate) fn test_event_queue() -> (Session, impl Iterator<Item = serde_json::Value>) {
    let (session, receiver) = tests::queued_session();
    let events = receiver
        .into_iter()
        .map(|capture| serde_json::to_value(capture.event).expect("encode analytics event"));
    (session, events)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    pub(super) fn queued_session() -> (Session, mpsc::Receiver<Capture>) {
        let (sender, receiver) = mpsc::sync_channel(QUEUE_CAPACITY);
        let (_, worker_done) = mpsc::sync_channel(0);
        (Session::new(sender, worker_done), receiver)
    }

    #[test]
    fn consent_is_off_by_default_and_do_not_track_overrides_it() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(CONSENT_FILE);

        assert_eq!(read_consent(&path)?, None);
        assert!(!make_status(false, true, false).active);
        set_consent(dir.path(), true)?;
        let consent = read_consent(&path)?.context("consent file is missing")?;
        set_consent(dir.path(), true)?;
        assert_eq!(read_consent(&path)?, Some(consent));
        assert!(make_status(true, true, false).active);
        assert!(!make_status(true, false, false).active);
        assert!(!make_status(true, true, true).active);
        set_consent(dir.path(), false)?;
        assert_eq!(read_consent(&path)?, None);
        Ok(())
    }

    #[test]
    fn queued_batches_are_sent_only_with_current_consent() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(CONSENT_FILE);
        set_consent(dir.path(), true)?;
        let consent = read_consent(&path)?.context("consent file is missing")?;
        let (session, receiver) = queued_session();
        for _ in 0..BATCH_CAPACITY {
            session.cell_succeeded();
        }
        drop(session);

        let mut sent = 0;
        let mut revoked = Ok(());
        send_batches(receiver, path.clone(), consent, |_| {
            sent += 1;
            revoked = set_consent(dir.path(), false);
        });
        revoked?;
        assert_eq!(sent, 1);
        assert_eq!(read_consent(&path)?, None);

        let (session, receiver) = queued_session();
        session.cell_succeeded();
        drop(session);
        fs::write(&path, "bad data")?;
        assert!(set_consent(dir.path(), true).is_err());
        send_batches(receiver, path, consent, |_| {
            panic!("a malformed consent file must prevent sending")
        });
        Ok(())
    }

    #[test]
    fn worker_batches_rapid_runs_and_flushes_the_final_partial_batch() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(CONSENT_FILE);
        set_consent(dir.path(), true)?;
        let consent = read_consent(&path)?.context("consent file is missing")?;
        let (session, receiver) = queued_session();
        for _ in 0..BATCH_CAPACITY * 2 {
            session.cell_succeeded();
        }
        drop(session);

        let mut sizes = Vec::new();
        send_batches(receiver, path, consent, |batch| sizes.push(batch.len()));
        assert_eq!(sizes, [BATCH_CAPACITY, BATCH_CAPACITY, 1]);
        Ok(())
    }

    #[test]
    fn destination_accepts_only_public_keys_and_official_hosts() {
        let us = "https://us.i.posthog.com";
        let eu = "https://eu.i.posthog.com";
        assert_eq!(
            Destination::new("phc_test", us).map(|destination| destination.url),
            Some("https://us.i.posthog.com/batch/"),
        );
        assert_eq!(
            Destination::new("phc_test", eu).map(|destination| destination.url),
            Some("https://eu.i.posthog.com/batch/"),
        );
        for host in [
            "https://us.i.posthog.com.example.com",
            "https://eu.i.posthog.com:443",
            "https://eu.i.posthog.com/path",
            "http://us.i.posthog.com",
            "https://us.i.posthog.com@example.com",
        ] {
            assert!(Destination::new("phc_test", host).is_none(), "{host}");
        }
        assert!(Destination::new("phx_test", us).is_none());
        assert!(Destination::new("phc_", us).is_none());
    }

    #[test]
    fn captures_a_session_start_and_every_successful_cell_with_fixed_fields() -> Result<()> {
        let (session, receiver) = queued_session();
        let (other_session, _) = queued_session();
        assert_ne!(session.distinct_id, other_session.distinct_id);

        for _ in 0..2 {
            session.cell_succeeded();
        }
        let session_id = session.distinct_id.clone();
        assert_eq!(Uuid::parse_str(&session_id)?.get_version_num(), 4);
        drop(session);

        let batch: Vec<_> = receiver.into_iter().collect();
        let wire = serde_json::to_value(Batch {
            api_key: "phc_test",
            batch: &batch,
        })?;
        let data = wire.as_object().context("expected a batch object")?;
        assert_eq!(data.len(), 2);
        assert_eq!(data["api_key"], "phc_test");
        let mut events = Vec::new();
        for event in data["batch"].as_array().context("expected event array")? {
            let fields = event.as_object().context("expected an event object")?;
            assert_eq!(fields.len(), 4);
            assert_eq!(fields["distinct_id"], session_id);
            let timestamp = fields["timestamp"]
                .as_str()
                .context("expected a timestamp")?;
            chrono::DateTime::parse_from_rfc3339(timestamp)?;
            assert_eq!(
                fields["properties"],
                json!({
                    "product": "turbobook",
                    "app_version": VERSION,
                    "is_debug_build": cfg!(debug_assertions),
                    "$process_person_profile": false,
                    "$geoip_disable": true,
                    "$ip": "0.0.0.0",
                })
            );
            events.push(fields["event"].as_str().context("expected an event name")?);
        }
        assert_eq!(
            events,
            [
                "turbobook_session_started",
                "turbobook_cell_succeeded",
                "turbobook_cell_succeeded",
            ]
        );
        Ok(())
    }
}
