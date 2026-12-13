use super::{ensure_no_extra, parse_column_family_id, required, usage};
use forgedb::{
    ColumnFamilies, Error, Options, PitrLimits, PitrReport, PitrRetention, PitrTarget, Result,
    apply_pitr_prune, create_pitr_archive, create_segmented_pitr_archive, inspect_pitr,
    list_pitr_points, list_pitr_segments, plan_pitr_prune, restore_pitr,
};

fn number(value: &str, field: &'static str) -> Result<u64> {
    value
        .parse()
        .map_err(|_| Error::invalid_argument(field, "ожидается целое неотрицательное число"))
}

pub(crate) fn run(command: &str, mut args: impl Iterator<Item = String>) -> Result<()> {
    let limits = PitrLimits::default();
    let options = Options::default();
    let report = match command {
        "pitr-init" => {
            let source = required(&mut args, "source")?;
            let archive = required(&mut args, "archive")?;
            match args.next().as_deref() {
                None => create_pitr_archive(source, archive, options, limits)?,
                Some("--segment-points") => {
                    let points = number(&required(&mut args, "segment_points")?, "segment_points")?;
                    ensure_no_extra(args)?;
                    create_segmented_pitr_archive(source, archive, points, options, limits)?
                }
                _ => return Err(Error::invalid_argument("pitr-init", usage())),
            }
        }
        "pitr-segments" => {
            let archive = required(&mut args, "archive")?;
            ensure_no_extra(args)?;
            let info = list_pitr_segments(archive, options, limits)?;
            println!(
                "base_point={} segment_points={} segments={}",
                info.base_point,
                info.segment_points,
                info.segments.len()
            );
            for segment in info.segments {
                println!(
                    "first_point={} last_point={} first_unix_ms={} last_unix_ms={} bytes={}",
                    segment.first_point,
                    segment.last_point,
                    segment.first_unix_ms,
                    segment.last_unix_ms,
                    segment.bytes
                );
            }
            info.report
        }
        "pitr-prune" => return prune(args),
        "pitr-info" => {
            let archive = required(&mut args, "archive")?;
            ensure_no_extra(args)?;
            inspect_pitr(archive, options, limits)?
        }
        "pitr-log" => {
            let archive = required(&mut args, "archive")?;
            let after = number(&args.next().unwrap_or_else(|| "0".into()), "after")?;
            let count = number(&args.next().unwrap_or_else(|| "50".into()), "count")?;
            ensure_no_extra(args)?;
            let count = usize::try_from(count)
                .map_err(|_| Error::invalid_argument("count", "ожидается 1..=4096"))?;
            for p in list_pitr_points(archive, after, count, options, limits)? {
                println!(
                    "point={} unix_ms={} family={} first_sequence={} last_sequence={}",
                    p.number,
                    p.unix_ms,
                    p.family.get(),
                    p.first_sequence,
                    p.last_sequence
                );
            }
            return Ok(());
        }
        "pitr-restore" => {
            let archive = required(&mut args, "archive")?;
            let dest = required(&mut args, "new_database")?;
            let target = match required(&mut args, "target")?.as_str() {
                "--latest" => PitrTarget::Latest,
                "--point" => PitrTarget::Point(number(&required(&mut args, "point")?, "point")?),
                "--time-ms" => {
                    PitrTarget::UnixMillis(number(&required(&mut args, "time_ms")?, "time_ms")?)
                }
                "--sequence" => PitrTarget::Sequence(
                    parse_column_family_id(&mut args)?,
                    number(&required(&mut args, "sequence")?, "sequence")?,
                ),
                _ => return Err(Error::invalid_argument("target", usage())),
            };
            ensure_no_extra(args)?;
            restore_pitr(archive, dest, target, options, limits)?
        }
        _ => return Err(Error::invalid_argument("pitr", usage())),
    };
    print_report(&report);
    Ok(())
}

fn print_report(report: &PitrReport) {
    println!(
        "point={} unix_ms={} base_unix_ms={} committed_bytes={} unsealed_bytes={}",
        report.point,
        report.unix_ms,
        report.base_unix_ms,
        report.committed_bytes,
        report.unsealed_bytes
    );
    for f in &report.families {
        println!(
            "family={} uuid={} sequence={}",
            f.id.get(),
            f.database_id,
            f.sequence.map_or(0, |s| s.get())
        );
    }
    if report.unsealed_bytes != 0 {
        eprintln!(
            "Есть данные за границей HEAD. Они не включены в копию. Откройте исходную базу с --pitr для сверки с WAL."
        );
    }
}

pub(crate) fn open(
    path: String,
    readonly: bool,
    archive: Option<String>,
) -> Result<ColumnFamilies> {
    if let Some(repo) = archive {
        if readonly {
            return Err(Error::invalid_argument(
                "pitr",
                "--pitr несовместим с --read-only",
            ));
        }
        ColumnFamilies::open_with_pitr(path, repo, Options::default(), PitrLimits::default())
    } else {
        ColumnFamilies::open(
            path,
            Options {
                read_only: readonly,
                create_if_missing: !readonly,
                ..Options::default()
            },
        )
    }
}

fn prune(mut args: impl Iterator<Item = String>) -> Result<()> {
    let archive = required(&mut args, "archive")?;
    let mut keep = None;
    let mut before_unix_ms = None;
    let mut apply = false;
    let mut expected = None;
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--keep-segments" if keep.is_none() => {
                let n = number(&required(&mut args, "keep_segments")?, "keep_segments")?;
                keep = Some(usize::try_from(n).map_err(|_| {
                    Error::invalid_argument("keep_segments", "число слишком велико")
                })?);
            }
            "--before-ms" if before_unix_ms.is_none() => {
                before_unix_ms = Some(number(&required(&mut args, "before_ms")?, "before_ms")?);
            }
            "--expect-plan" if expected.is_none() => expected = Some(required(&mut args, "plan")?),
            "--apply" if !apply => apply = true,
            _ => return Err(Error::invalid_argument("pitr-prune", usage())),
        }
    }
    let keep_segments =
        keep.ok_or_else(|| Error::invalid_argument("keep_segments", "укажите --keep-segments K"))?;
    let limits = PitrLimits::default();
    let options = Options::default();
    let plan = plan_pitr_prune(
        &archive,
        PitrRetention {
            keep_segments,
            before_unix_ms,
        },
        options.clone(),
        limits,
    )?;
    let fingerprint: String = plan
        .fingerprint()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if expected.is_some_and(|s| !s.eq_ignore_ascii_case(&fingerprint)) {
        return Err(Error::invalid_argument(
            "plan",
            "архив или условия хранения изменились, повторите просмотр",
        ));
    }
    println!(
        "mode={} base_point={} new_base_point={} latest_point={} remove_segments={} keep_segments={} remove_log_bytes={} plan={fingerprint}",
        if apply { "apply" } else { "dry-run" },
        plan.base_point,
        plan.new_base_point,
        plan.latest_point,
        plan.remove_segments,
        plan.keep_segments,
        plan.remove_log_bytes
    );
    if apply {
        print_report(&apply_pitr_prune(archive, &plan, options, limits)?);
    }
    Ok(())
}
