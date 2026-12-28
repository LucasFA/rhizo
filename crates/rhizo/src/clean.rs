//! `rhizo clean`: removes what wasn't used for some time from rhizo's own
//! cache and the profile.

use std::process::ExitCode;
use std::time::Duration;

use rhizo_build::clean::{self, Item, Kind};
use rhizo_build::profile::Profile;

use crate::query::fail;
use crate::{Opts, json_str};

pub fn run(o: &Opts) -> Result<ExitCode, String> {
    if let Some(a) = o.args.first() {
        return Err(format!("clean: unexpected argument {a:?}"));
    }
    let (json, dry_run) = (o.has("--json"), o.has("--dry-run"));
    let days = o.count("--older-than")?.unwrap_or(30);
    let age = Duration::from_secs((days as u64).saturating_mul(86_400));
    let cleaned = match Profile::new(o.value("--profile")).and_then(|p| clean::clean(&p, age, dry_run)) {
        Ok(cleaned) => cleaned,
        Err(e) => return fail(e, json),
    };
    let sum = |items: &[Item]| items.iter().map(|i| i.bytes).sum::<u64>();
    if json {
        for item in &cleaned.removed {
            outln!(
                r#"{{"kind":"{}","path":{},"bytes":{},"lastUsed":{}}}"#,
                item.kind.name(),
                json_str(&item.path.to_string_lossy()),
                item.bytes,
                item.last_used
            );
        }
        let (removed, kept) = (&cleaned.removed, &cleaned.kept);
        outln!(
            r#"{{"summary":{{"removed":{},"freed":{},"kept":{},"left":{},"dryRun":{dry_run}}}}}"#,
            removed.len(),
            sum(removed),
            kept.len(),
            sum(kept)
        );
        return Ok(ExitCode::SUCCESS);
    }
    let mib = |bytes: u64| format!("{:.1} MiB", bytes as f64 / f64::from(1 << 20));
    for kind in Kind::ALL {
        let of = |items: &[Item]| {
            let sizes: Vec<u64> = items.iter().filter(|i| i.kind == kind).map(|i| i.bytes).collect();
            (sizes.len(), mib(sizes.iter().sum()))
        };
        let ((removed, freed), (kept, left)) = (of(&cleaned.removed), of(&cleaned.kept));
        outln!("{:7} removed {removed} ({freed}), kept {kept} ({left})", kind.name());
    }
    let what = if dry_run { "would free" } else { "freed" };
    outln!("{what} {}, not used for {days} days", mib(sum(&cleaned.removed)));
    Ok(ExitCode::SUCCESS)
}
