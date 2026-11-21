use crate::{
    model::{Job, Phase, Registry},
    systemd::control,
};
use anyhow::{Context, Result, ensure};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{Error as DeError, IgnoredAny, MapAccess, Visitor},
};
use std::{collections::HashSet, fmt};

const FORMAT: &str = "agent-dispatcher.usage.v1";
const SOURCE: &str = "systemd_journal";
const MESSAGE_ID: &str = "ae8f7b866b0347b9af31fe1c80b127c0";
const MAX_RESPONSE_BYTES: usize = 262144;

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct UsageReport {
    pub format: &'static str,
    pub job_id: u64,
    pub namespace: String,
    pub unit: String,
    pub boot_id: Option<String>,
    pub phase: Phase,
    pub status: &'static str,
    pub reason: Option<String>,
    pub source: &'static str,
    pub memory_peak_bytes: Option<u64>,
    pub memory_swap_peak_bytes: Option<u64>,
    pub cpu_usage_ns: Option<u64>,
    pub recorded_at_unix_micros: Option<u64>,
}

struct JournalRecord {
    message_id: String,
    cpu_usage_ns: Option<String>,
    memory_peak: Option<String>,
    memory_swap_peak: Option<String>,
    user_unit: String,
    systemd_user_unit: String,
    uid: String,
    boot_id: String,
    realtime_timestamp: Option<String>,
}

impl<'de> Deserialize<'de> for JournalRecord {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct RecordVisitor;

        impl<'de> Visitor<'de> for RecordVisitor {
            type Value = JournalRecord;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("one systemd journal JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut seen = HashSet::new();
                let mut message_id = None;
                let mut cpu_usage_ns = None;
                let mut memory_peak = None;
                let mut memory_swap_peak = None;
                let mut user_unit = None;
                let mut systemd_user_unit = None;
                let mut uid = None;
                let mut boot_id = None;
                let mut realtime_timestamp = None;

                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(A::Error::custom(format!("duplicate journal field {key}")));
                    }
                    match key.as_str() {
                        "MESSAGE_ID" => message_id = Some(map.next_value::<String>()?),
                        "CPU_USAGE_NSEC" => cpu_usage_ns = Some(map.next_value::<String>()?),
                        "MEMORY_PEAK" => memory_peak = Some(map.next_value::<String>()?),
                        "MEMORY_SWAP_PEAK" => memory_swap_peak = Some(map.next_value::<String>()?),
                        "USER_UNIT" => user_unit = Some(map.next_value::<String>()?),
                        "_SYSTEMD_USER_UNIT" => {
                            systemd_user_unit = Some(map.next_value::<String>()?)
                        }
                        "_UID" => uid = Some(map.next_value::<String>()?),
                        "_BOOT_ID" => boot_id = Some(map.next_value::<String>()?),
                        "__REALTIME_TIMESTAMP" => {
                            realtime_timestamp = Some(map.next_value::<String>()?)
                        }
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }

                Ok(JournalRecord {
                    message_id: message_id.ok_or_else(|| A::Error::missing_field("MESSAGE_ID"))?,
                    cpu_usage_ns,
                    memory_peak,
                    memory_swap_peak,
                    user_unit: user_unit.ok_or_else(|| A::Error::missing_field("USER_UNIT"))?,
                    systemd_user_unit: systemd_user_unit
                        .ok_or_else(|| A::Error::missing_field("_SYSTEMD_USER_UNIT"))?,
                    uid: uid.ok_or_else(|| A::Error::missing_field("_UID"))?,
                    boot_id: boot_id.ok_or_else(|| A::Error::missing_field("_BOOT_ID"))?,
                    realtime_timestamp,
                })
            }
        }

        deserializer.deserialize_map(RecordVisitor)
    }
}

struct Accounting {
    memory_peak_bytes: Option<u64>,
    memory_swap_peak_bytes: Option<u64>,
    cpu_usage_ns: Option<u64>,
    recorded_at_unix_micros: Option<u64>,
}

pub fn read(registry: &Registry, id: u64) -> Result<UsageReport> {
    let job = registry
        .jobs
        .iter()
        .find(|job| job.id == id)
        .with_context(|| format!("unknown job ID {id}"))?;
    let boot_id = job.boot_id.as_deref().map(normalize_boot_id).transpose()?;

    if job.phase == Phase::Queued || job.started_at.is_none() || boot_id.is_none() {
        return Ok(report(
            registry,
            job,
            boot_id,
            "unavailable",
            Some("job_not_started"),
            None,
        ));
    }

    if !job.phase.is_terminal() {
        return Ok(report(
            registry,
            job,
            boot_id,
            "pending",
            Some("job_not_terminal"),
            None,
        ));
    }

    let boot_id = boot_id.expect("checked above");
    let uid = unsafe { libc::geteuid() };
    let args = [
        "--user".to_owned(),
        "--no-pager".to_owned(),
        "--output=json".to_owned(),
        "--lines=1".to_owned(),
        "--output-fields=MESSAGE_ID,CPU_USAGE_NSEC,MEMORY_PEAK,MEMORY_SWAP_PEAK,USER_UNIT,_SYSTEMD_USER_UNIT,_UID,_BOOT_ID".to_owned(),
        format!("USER_UNIT={}", job.unit),
        "_SYSTEMD_USER_UNIT=init.scope".to_owned(),
        format!("_UID={uid}"),
        format!("_BOOT_ID={boot_id}"),
        format!("MESSAGE_ID={MESSAGE_ID}"),
    ];
    let output = control("/usr/bin/journalctl", &args, 5).context("journal read failed")?;
    ensure!(output.status.success(), "journal read failed");

    let Some(accounting) = parse_journal_output(&output.stdout, &job.unit, &boot_id, uid)? else {
        return Ok(report(
            registry,
            job,
            Some(boot_id),
            "unavailable",
            Some("no_retained_accounting_record"),
            None,
        ));
    };

    let available = accounting.memory_peak_bytes.is_some()
        || accounting.memory_swap_peak_bytes.is_some()
        || accounting.cpu_usage_ns.is_some();
    Ok(report(
        registry,
        job,
        Some(boot_id),
        if available {
            "available"
        } else {
            "unavailable"
        },
        (!available).then_some("accounting_fields_unavailable"),
        Some(accounting),
    ))
}

fn report(
    registry: &Registry,
    job: &Job,
    boot_id: Option<String>,
    status: &'static str,
    reason: Option<&'static str>,
    accounting: Option<Accounting>,
) -> UsageReport {
    UsageReport {
        format: FORMAT,
        job_id: job.id,
        namespace: registry.namespace.clone(),
        unit: job.unit.clone(),
        boot_id,
        phase: job.phase,
        status,
        reason: reason.map(str::to_owned),
        source: SOURCE,
        memory_peak_bytes: accounting
            .as_ref()
            .and_then(|value| value.memory_peak_bytes),
        memory_swap_peak_bytes: accounting
            .as_ref()
            .and_then(|value| value.memory_swap_peak_bytes),
        cpu_usage_ns: accounting.as_ref().and_then(|value| value.cpu_usage_ns),
        recorded_at_unix_micros: accounting.and_then(|value| value.recorded_at_unix_micros),
    }
}

fn normalize_boot_id(value: &str) -> Result<String> {
    let bytes = value.as_bytes();
    let mut normalized = String::with_capacity(32);
    if bytes.len() == 32 {
        ensure!(
            bytes.iter().all(u8::is_ascii_hexdigit),
            "invalid Linux boot UUID"
        );
        normalized.extend(
            value
                .chars()
                .map(|character| character.to_ascii_lowercase()),
        );
        return Ok(normalized);
    }

    ensure!(bytes.len() == 36, "invalid Linux boot UUID");
    for (index, byte) in bytes.iter().enumerate() {
        if [8, 13, 18, 23].contains(&index) {
            ensure!(*byte == b'-', "invalid Linux boot UUID");
        } else {
            ensure!(byte.is_ascii_hexdigit(), "invalid Linux boot UUID");
            normalized.push((*byte as char).to_ascii_lowercase());
        }
    }
    ensure!(normalized.len() == 32, "invalid Linux boot UUID");
    Ok(normalized)
}

fn parse_decimal(value: &str, field: &str, sentinel: bool) -> Result<Option<u64>> {
    ensure!(
        !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()),
        "invalid decimal {field}"
    );
    let value = value
        .parse::<u64>()
        .with_context(|| format!("invalid decimal {field}"))?;
    if sentinel && value == u64::MAX {
        Ok(None)
    } else {
        Ok(Some(value))
    }
}

fn parse_optional_stat(value: Option<&str>, field: &str) -> Result<Option<u64>> {
    value
        .map(|value| parse_decimal(value, field, true))
        .transpose()
        .map(Option::flatten)
}

fn parse_journal_output(
    output: &[u8],
    unit: &str,
    boot_id: &str,
    uid: libc::uid_t,
) -> Result<Option<Accounting>> {
    ensure!(
        output.len() <= MAX_RESPONSE_BYTES,
        "journal response too large"
    );
    if output.iter().all(|byte| byte.is_ascii_whitespace()) {
        return Ok(None);
    }

    let mut deserializer = serde_json::Deserializer::from_slice(output);
    let record = JournalRecord::deserialize(&mut deserializer).context("invalid journal record")?;
    deserializer.end().context("expected one journal record")?;

    ensure!(
        record.message_id == MESSAGE_ID,
        "journal message identity mismatch"
    );
    ensure!(record.user_unit == unit, "journal unit identity mismatch");
    ensure!(
        record.systemd_user_unit == "init.scope",
        "journal manager identity mismatch"
    );
    ensure!(
        record.uid == uid.to_string(),
        "journal UID identity mismatch"
    );
    ensure!(
        normalize_boot_id(&record.boot_id)? == boot_id,
        "journal boot identity mismatch"
    );

    Ok(Some(Accounting {
        cpu_usage_ns: parse_optional_stat(record.cpu_usage_ns.as_deref(), "CPU_USAGE_NSEC")?,
        memory_peak_bytes: parse_optional_stat(record.memory_peak.as_deref(), "MEMORY_PEAK")?,
        memory_swap_peak_bytes: parse_optional_stat(
            record.memory_swap_peak.as_deref(),
            "MEMORY_SWAP_PEAK",
        )?,
        recorded_at_unix_micros: record
            .realtime_timestamp
            .as_deref()
            .map(|value| parse_decimal(value, "__REALTIME_TIMESTAMP", false))
            .transpose()?
            .flatten(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const UNIT: &str = "ad0123456789abcdef0123456789abcdefj7.service";
    const BOOT: &str = "0123456789abcdef0123456789abcdef";
    const UID: libc::uid_t = 1000;

    fn event() -> Value {
        json!({
            "MESSAGE_ID": MESSAGE_ID,
            "CPU_USAGE_NSEC": "123456",
            "MEMORY_PEAK": "4096",
            "MEMORY_SWAP_PEAK": "2048",
            "USER_UNIT": UNIT,
            "_SYSTEMD_USER_UNIT": "init.scope",
            "_UID": "1000",
            "_BOOT_ID": "01234567-89AB-CDEF-0123-456789ABCDEF",
            "__REALTIME_TIMESTAMP": "1782400000123456"
        })
    }

    fn parse_value(value: &Value) -> Result<Option<Accounting>> {
        parse_journal_output(&serde_json::to_vec(value)?, UNIT, BOOT, UID)
    }

    #[test]
    fn parses_accounting_metrics_and_timestamp() {
        let accounting = parse_value(&event()).unwrap().unwrap();
        assert_eq!(accounting.cpu_usage_ns, Some(123456));
        assert_eq!(accounting.memory_peak_bytes, Some(4096));
        assert_eq!(accounting.memory_swap_peak_bytes, Some(2048));
        assert_eq!(accounting.recorded_at_unix_micros, Some(1782400000123456));
    }

    #[test]
    fn explicit_zero_missing_and_sentinel_metrics_remain_distinct() {
        let mut value = event();
        value["CPU_USAGE_NSEC"] = json!("0");
        value["MEMORY_PEAK"] = json!("18446744073709551615");
        value.as_object_mut().unwrap().remove("MEMORY_SWAP_PEAK");
        let accounting = parse_value(&value).unwrap().unwrap();
        assert_eq!(accounting.cpu_usage_ns, Some(0));
        assert_eq!(accounting.memory_peak_bytes, None);
        assert_eq!(accounting.memory_swap_peak_bytes, None);
    }

    #[test]
    fn whitespace_only_output_has_no_record() {
        assert!(
            parse_journal_output(b" \n\t", UNIT, BOOT, UID)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn rejects_mismatched_identity_fields() {
        for (field, value) in [
            ("USER_UNIT", json!("other.service")),
            ("_BOOT_ID", json!("ffffffffffffffffffffffffffffffff")),
            ("_SYSTEMD_USER_UNIT", json!("other.scope")),
            ("_UID", json!("1001")),
            ("MESSAGE_ID", json!("00000000000000000000000000000000")),
        ] {
            let mut record = event();
            record[field] = value;
            assert!(
                parse_value(&record).is_err(),
                "accepted mismatch in {field}"
            );
        }
    }

    #[test]
    fn rejects_malformed_stats_duplicate_fields_and_multiple_records() {
        for value in [
            json!("-1"),
            json!("18446744073709551616"),
            json!("12x"),
            json!(["1", "2"]),
        ] {
            let mut record = event();
            record["CPU_USAGE_NSEC"] = value;
            assert!(parse_value(&record).is_err());
        }

        let duplicate = format!(
            "{{\"MESSAGE_ID\":\"{MESSAGE_ID}\",\"MESSAGE_ID\":\"{MESSAGE_ID}\",\"USER_UNIT\":\"{UNIT}\",\"_SYSTEMD_USER_UNIT\":\"init.scope\",\"_UID\":\"1000\",\"_BOOT_ID\":\"{BOOT}\"}}"
        );
        assert!(parse_journal_output(duplicate.as_bytes(), UNIT, BOOT, UID).is_err());

        let event = serde_json::to_string(&event()).unwrap();
        let multiple = format!("{event}\n{event}\n");
        assert!(parse_journal_output(multiple.as_bytes(), UNIT, BOOT, UID).is_err());
    }

    #[test]
    fn rejects_oversized_output_and_invalid_boot_ids() {
        assert!(
            parse_journal_output(&vec![b' '; MAX_RESPONSE_BYTES + 1], UNIT, BOOT, UID).is_err()
        );
        for invalid in [
            "",
            "0123456789abcdef0123456789abcdeg",
            "01234567-89ab-cdef-0123-456789abcde",
        ] {
            assert!(normalize_boot_id(invalid).is_err());
        }
        assert_eq!(
            normalize_boot_id("01234567-89AB-CDEF-0123-456789ABCDEF").unwrap(),
            BOOT
        );
    }
}
