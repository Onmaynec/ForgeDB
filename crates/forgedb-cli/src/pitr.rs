use super::{ensure_no_extra, parse_column_family_id, required, usage};
use forgedb::{
    ColumnFamilies, Error, Options, PitrLimits, PitrReport, PitrTarget, Result,
    create_pitr_archive, inspect_pitr, list_pitr_points, restore_pitr,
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
            ensure_no_extra(args)?;
            create_pitr_archive(source, archive, options, limits)?
        }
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
