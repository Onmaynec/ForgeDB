//! Версионированный машинный вывод doctor без внешнего JSON codec.
use forgedb::{
    ColumnFamilies, Error, FileInventory, Options, RecoveryDiagnostics, RecoveryPlan, Result,
    VerifyOptions, VerifyReport,
};
use std::fmt::Write as _;
use std::path::Path;

fn string(value: &str) -> String {
    let mut out = String::from("\"");
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c <= '\u{001f}' => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn strings(values: &[String]) -> String {
    format!(
        "[{}]",
        values
            .iter()
            .map(|value| string(value))
            .collect::<Vec<_>>()
            .join(",")
    )
}

fn object(fields: &[(&str, String)]) -> String {
    format!(
        "{{{}}}",
        fields
            .iter()
            .map(|(key, value)| format!("{}:{}", string(key), value))
            .collect::<Vec<_>>()
            .join(",")
    )
}

fn inventory(value: &FileInventory) -> String {
    object(&[
        ("live_metadata", strings(&value.live_metadata)),
        ("live_wal", strings(&value.live_wal)),
        ("live_sst", strings(&value.live_sst)),
        ("obsolete", strings(&value.obsolete)),
        ("orphan_sst", strings(&value.orphan_sst)),
        ("temporary", strings(&value.temporary)),
        ("backup_artifacts", strings(&value.backup_artifacts)),
        ("user_files", strings(&value.user_files)),
        ("unknown", strings(&value.unknown)),
        ("blockers", strings(&value.blockers)),
    ])
}

fn sequence(value: Option<forgedb::SequenceNumber>) -> String {
    value.map_or_else(|| "null".to_owned(), |v| v.get().to_string())
}

fn plan(report: &RecoveryDiagnostics) -> String {
    let p = &report.plan;
    let wals = report
        .wals
        .iter()
        .map(|w| {
            object(&[
                ("name", string(&w.name)),
                ("previous", w.previous.to_string()),
                ("physical_bytes", w.physical_bytes.to_string()),
                ("valid_bytes", w.valid_bytes.to_string()),
                ("frames", w.frames.to_string()),
                ("operations", w.operations.to_string()),
                ("first_sequence", sequence(w.first_sequence)),
                ("last_sequence", sequence(w.last_sequence)),
                ("truncated_tail", w.truncated_tail.to_string()),
            ])
        })
        .collect::<Vec<_>>()
        .join(",");
    object(&[
        ("selected_manifest", string(&p.selected_manifest)),
        ("replay_wals", strings(&p.replay_wals)),
        ("live_sstables", strings(&p.live_sstables)),
        ("obsolete_files", strings(&p.obsolete_files)),
        ("orphan_files", strings(&p.orphan_files)),
        ("temporary_files", strings(&p.temporary_files)),
        ("backup_artifacts", strings(&p.backup_artifacts)),
        ("user_files", strings(&p.user_files)),
        ("unknown_files", strings(&p.unknown_files)),
        ("planned_safe_cleanup", strings(&p.planned_safe_cleanup)),
        ("warnings", strings(&p.warnings)),
        ("blockers", strings(&p.blockers)),
        ("manifest_bytes", report.manifest_bytes.to_string()),
        (
            "manifest_valid_bytes",
            report.manifest_valid_bytes.to_string(),
        ),
        ("manifest_edits", report.manifest_edits.to_string()),
        (
            "manifest_truncated_tail",
            report.manifest_truncated_tail.to_string(),
        ),
        ("wals", format!("[{wals}]")),
        ("retirement_records", report.retirement_records.to_string()),
    ])
}

fn verify(report: &VerifyReport) -> String {
    object(&[
        ("deep", report.deep.to_string()),
        ("level_count", report.level_count.to_string()),
        ("live_sstables", report.live_sstables.to_string()),
        ("entries_checked", report.entries_checked.to_string()),
        (
            "oldest_active_snapshot",
            sequence(report.oldest_active_snapshot),
        ),
        ("inventory", inventory(&report.inventory)),
        ("warnings", strings(&report.warnings)),
    ])
}

pub(crate) fn doctor(path: &Path, deep: bool) -> Result<()> {
    let mut recovery = "null".to_owned();
    let mut verified = Vec::new();
    let result = (|| -> Result<()> {
        let diagnostics = RecoveryPlan::inspect_diagnostics(path)?;
        recovery = plan(&diagnostics);
        if !diagnostics.plan.can_open_normally() {
            return Err(Error::corruption(
                "doctor recovery plan",
                "обнаружены препятствия для открытия",
            ));
        }
        let families = ColumnFamilies::open(
            path,
            Options {
                read_only: true,
                create_if_missing: false,
                ..Options::default()
            },
        )?;
        let opts = if deep {
            VerifyOptions::deep()
        } else {
            VerifyOptions::quick()
        };
        let mut failure = None;
        for info in families.list()? {
            let (report, error) = match families.verify(info.id, opts) {
                Ok(report) => (verify(&report), "null".to_owned()),
                Err(error) => {
                    let description = string(&error.to_string());
                    if failure.is_none() {
                        failure = Some(error);
                    }
                    ("null".to_owned(), description)
                }
            };
            verified.push(object(&[
                ("id", info.id.get().to_string()),
                ("name", string(&info.name)),
                ("report", report),
                ("error", error),
            ]));
        }
        let closing = families.close();
        if let Some(error) = failure {
            return Err(error);
        }
        closing
    })();
    let error = result
        .as_ref()
        .err()
        .map_or_else(|| "null".into(), |error| string(&error.to_string()));
    println!(
        "{}",
        object(&[
            ("schema_version", "1".into()),
            ("version", string(env!("CARGO_PKG_VERSION"))),
            ("database", string(&path.to_string_lossy())),
            ("deep", deep.to_string()),
            (
                "status",
                string(if result.is_ok() { "OK" } else { "ERROR" })
            ),
            ("recovery", recovery),
            ("families", format!("[{}]", verified.join(","))),
            ("error", error),
        ])
    );
    result
}
