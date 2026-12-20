//! Thread-safe unified event emitter and JSONL reader.

use serde_json::{Map, Value};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::SdkError;
use crate::models::{Event, PROTOCOL_VERSION};

pub type EventCallback<'a> = &'a mut dyn FnMut(&Event);

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
}

/// UTC timestamp formatted as `YYYY-MM-DDTHH:MM:SS.mmmZ`.
pub fn utc_timestamp() -> String {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = elapsed.as_secs() as i64;
    let millis = elapsed.subsec_millis();
    let days = seconds.div_euclid(86_400);
    let seconds_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = seconds_of_day / 3_600;
    let minute = (seconds_of_day % 3_600) / 60;
    let second = seconds_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

pub struct EventEmitter<'a> {
    tool: String,
    job_id: String,
    seq: u64,
    on_event: Option<EventCallback<'a>>,
    file: Option<BufWriter<File>>,
}

impl<'a> EventEmitter<'a> {
    pub fn new(
        tool: &str,
        job_id: &str,
        on_event: Option<EventCallback<'a>>,
        event_file: Option<&Path>,
    ) -> Result<Self, SdkError> {
        let file = if let Some(path) = event_file {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            Some(BufWriter::new(File::create(path)?))
        } else {
            None
        };
        Ok(Self {
            tool: tool.to_string(),
            job_id: job_id.to_string(),
            seq: 0,
            on_event,
            file,
        })
    }

    pub fn emit(&mut self, stage: &str, state: &str, payload: Map<String, Value>) -> Event {
        self.seq += 1;
        let event = Event {
            protocol_version: PROTOCOL_VERSION.to_string(),
            tool: self.tool.clone(),
            job_id: self.job_id.clone(),
            seq: self.seq,
            timestamp: utc_timestamp(),
            stage: stage.to_string(),
            state: state.to_string(),
            payload,
        };
        if let Some(file) = self.file.as_mut() {
            if let Ok(line) = event.to_json() {
                let _ = file.write_all(line.as_bytes());
                let _ = file.write_all(b"\n");
                let _ = file.flush();
            }
        }
        if let Some(callback) = self.on_event.as_mut() {
            callback(&event);
        }
        event
    }

    pub fn flush(&mut self) {
        if let Some(file) = self.file.as_mut() {
            let _ = file.flush();
        }
    }
}

/// Read a protocol event JSONL file into memory.
pub fn read_events(path: impl AsRef<Path>) -> Result<Vec<Event>, SdkError> {
    let path: PathBuf = path.as_ref().to_path_buf();
    let file = File::open(&path)?;
    let reader = BufReader::new(file);
    let mut events = Vec::new();
    for line in reader.lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        events.push(Event::from_json(trimmed)?);
    }
    Ok(events)
}
