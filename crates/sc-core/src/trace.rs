//! Versioned JSONL trace schema for read-only desktop hwmon observation (`sc observe`)
//! and offline analysis / counterfactual policy simulation (`sc analyze`).

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{BufRead, Write};

pub const TRACE_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TraceRecord {
    Header(TraceHeader),
    Sample(TraceSample),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceHeader {
    pub schema_version: u32,
    pub host: String,
    pub started_at_unix_s: u64,
    pub interval_ms: u64,
    pub include_ec: bool,
    pub sensors: Vec<TraceSensorMeta>,
    pub fans: Vec<TraceFanMeta>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceSensorMeta {
    pub name: String,
    pub hwmon: String,
    pub index: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hwmon_instance: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceFanMeta {
    pub name: String,
    pub hwmon: String,
    pub pwm_index: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hwmon_instance: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceFanSample {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pwm: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rpm: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceSample {
    pub elapsed_s: f64,
    pub unix_s: f64,
    pub temps_c: BTreeMap<String, f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parked_sensors: Vec<String>,
    pub fans: BTreeMap<String, TraceFanSample>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub power_w: BTreeMap<String, f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load_avg_1m: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_util_pct: Option<f64>,
}

/// Write one JSONL trace record and flush.
pub fn write_record(writer: &mut impl Write, record: &TraceRecord) -> Result<()> {
    serde_json::to_writer(&mut *writer, record).context("serialize trace record")?;
    writer.write_all(b"\n").context("write trace newline")?;
    writer.flush().context("flush trace output")?;
    Ok(())
}

/// Read a JSONL trace stream into its optional header and ordered samples.
pub fn read_trace(reader: impl BufRead) -> Result<(Option<TraceHeader>, Vec<TraceSample>)> {
    let mut header: Option<TraceHeader> = None;
    let mut samples: Vec<TraceSample> = Vec::new();

    for (idx, line_res) in reader.lines().enumerate() {
        let line_no = idx + 1;
        let line = line_res.with_context(|| format!("failed to read trace line {line_no}"))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let record: TraceRecord = serde_json::from_str(trimmed)
            .with_context(|| format!("invalid trace JSON at line {line_no}"))?;
        match record {
            TraceRecord::Header(h) => {
                ensure!(
                    h.schema_version == TRACE_SCHEMA_VERSION,
                    "unsupported trace schema_version {} at line {line_no} (expected {TRACE_SCHEMA_VERSION})",
                    h.schema_version
                );
                if header.is_some() {
                    bail!("duplicate trace header at line {line_no}");
                }
                header = Some(h);
            }
            TraceRecord::Sample(s) => {
                ensure!(
                    s.elapsed_s.is_finite() && s.elapsed_s >= 0.0,
                    "invalid elapsed_s at line {line_no}"
                );
                samples.push(s);
            }
        }
    }

    ensure!(!samples.is_empty(), "trace contains no samples");
    Ok((header, samples))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn sample_header() -> TraceHeader {
        TraceHeader {
            schema_version: TRACE_SCHEMA_VERSION,
            host: "atlas".into(),
            started_at_unix_s: 1_700_000_000,
            interval_ms: 1000,
            include_ec: true,
            sensors: vec![TraceSensorMeta {
                name: "cpu".into(),
                hwmon: "k10temp".into(),
                index: 1,
                hwmon_instance: None,
                label: Some("Tctl".into()),
            }],
            fans: vec![TraceFanMeta {
                name: "fan2".into(),
                hwmon: "nct6799".into(),
                pwm_index: 2,
                hwmon_instance: None,
            }],
        }
    }

    #[test]
    fn roundtrip_trace_jsonl_ignores_blank_lines() {
        let mut buf = Vec::new();
        write_record(&mut buf, &TraceRecord::Header(sample_header())).unwrap();
        buf.extend_from_slice(b"\n");
        write_record(
            &mut buf,
            &TraceRecord::Sample(TraceSample {
                elapsed_s: 0.0,
                unix_s: 1_700_000_000.0,
                temps_c: BTreeMap::from([("cpu".into(), 72.5)]),
                parked_sensors: Vec::new(),
                fans: BTreeMap::from([(
                    "fan2".into(),
                    TraceFanSample {
                        pwm: Some(100),
                        rpm: Some(900),
                        enable: Some(1),
                    },
                )]),
                power_w: BTreeMap::new(),
                load_avg_1m: Some(1.5),
                cpu_util_pct: Some(12.0),
            }),
        )
        .unwrap();

        let (header, samples) = read_trace(Cursor::new(buf)).unwrap();
        assert_eq!(header.unwrap().host, "atlas");
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].temps_c["cpu"], 72.5);
    }

    #[test]
    fn read_trace_rejects_bad_schema_corrupt_line_and_empty_samples() {
        let bad_schema = r#"{"kind":"header","schema_version":99,"host":"x","started_at_unix_s":0,"interval_ms":1000,"include_ec":false,"sensors":[],"fans":[]}"#;
        assert!(read_trace(Cursor::new(bad_schema))
            .unwrap_err()
            .to_string()
            .contains("unsupported trace schema_version"));

        let corrupt = "\n{not json}\n";
        assert!(read_trace(Cursor::new(corrupt))
            .unwrap_err()
            .to_string()
            .contains("line 2"));

        let header_only =
            serde_json::to_string(&TraceRecord::Header(sample_header())).unwrap() + "\n";
        assert!(read_trace(Cursor::new(header_only))
            .unwrap_err()
            .to_string()
            .contains("no samples"));
    }
}
