use anyhow::{Context, Result, bail};
use clap::{Parser, ValueEnum};
use serde::Serialize;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::{self, BufWriter, Write};
use std::num::NonZeroUsize;
use std::path::PathBuf;

use crate::{
    PrimerSummary, ReferencePolicy, ScanDetail, ScanOptions, ScanSettings, load_primers,
    scan_references_with_settings,
};

const MAX_THREAD_MULTIPLIER: usize = 4;
const DEFAULT_MAX_COLLECTED_HITS: usize = 1_000_000;

pub fn run() -> Result<()> {
    let cli = Cli::parse();
    execute(cli)
}

pub fn run_from_args<I, T>(args: I) -> Result<()>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cli = Cli::parse_from(args);
    execute(cli)
}

/// Parses and executes scanner arguments without exiting the caller's process.
/// Clap help/version requests are returned as clap::Error inside anyhow::Error.
pub fn try_run_from_args<I, T>(args: I) -> Result<()>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cli = Cli::try_parse_from(args)?;
    execute(cli)
}

fn execute(cli: Cli) -> Result<()> {
    let output_path = cli.output.as_ref().filter(|path| path.as_os_str() != "-");
    if let Some(path) = output_path {
        match std::fs::symlink_metadata(path) {
            Ok(_) => bail!("output '{}' already exists", path.display()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("cannot inspect output '{}'", path.display()));
            }
        }
    }
    let primers = load_primers(&cli.primers)
        .with_context(|| format!("failed loading primers from '{}'", cli.primers.display()))?;

    let options = ScanOptions {
        max_mismatches: cli.max_mismatches,
        scan_reverse_complement: !cli.no_revcomp,
    };

    let max_threads = available_threads()
        .saturating_mul(MAX_THREAD_MULTIPLIER)
        .max(1);
    let threads = cli.threads.max(1).min(max_threads);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()
        .context("failed to create rayon thread pool")?;

    let aggregate = cli.summary || cli.count_only;
    let settings = ScanSettings {
        detail: if aggregate {
            ScanDetail::Summary
        } else {
            ScanDetail::Hits
        },
        max_hits: if aggregate {
            None
        } else {
            Some(cli.max_hits.unwrap_or(DEFAULT_MAX_COLLECTED_HITS))
        },
        reference_policy: cli.reference_policy.into(),
    };
    let scan = pool.install(|| {
        scan_references_with_settings(&cli.references, &primers, &options, &settings)
    })?;

    if let Some(path) = output_path {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .with_context(|| format!("cannot create output '{}'", path.display()))?;
        return emit_result(&mut BufWriter::new(file), &scan, &cli);
    }
    let mut out = BufWriter::new(io::stdout().lock());
    let output = emit_result(&mut out, &scan, &cli);
    match output {
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe) =>
        {
            Ok(())
        }
        other => other,
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ReferenceMode {
    Compatible,
    Strict,
    Concrete,
}

impl From<ReferenceMode> for ReferencePolicy {
    fn from(value: ReferenceMode) -> Self {
        match value {
            ReferenceMode::Compatible => Self::Compatible,
            ReferenceMode::Strict => Self::Strict,
            ReferenceMode::Concrete => Self::Concrete,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    version,
    about = "Fast Rust primer off-target scanner for FASTA references"
)]
struct Cli {
    /// Primer panel file (.tsv or .csv). Format: name<tab>sequence.
    #[arg(long, short = 'p')]
    primers: PathBuf,

    /// Reference FASTA file(s), plain text or .gz.
    #[arg(long = "reference", short = 'r', value_name = "FASTA", required = true)]
    references: Vec<PathBuf>,

    /// Allowed substitutions per hit.
    #[arg(long = "max-mismatches", short = 'k', default_value_t = 1)]
    max_mismatches: usize,

    /// Reference symbols: compatible uses IUPAC intersection, strict rejects unknown bases,
    /// and concrete counts ambiguous reference symbols as mismatches.
    #[arg(long, value_enum, default_value = "compatible")]
    reference_policy: ReferenceMode,

    /// Disable reverse-complement scanning.
    #[arg(long)]
    no_revcomp: bool,

    /// Emit one JSON object per line instead of TSV.
    #[arg(long)]
    json: bool,

    /// Write to a new output file instead of stdout. Existing files are never overwritten.
    #[arg(long, value_name = "FILE")]
    output: Option<PathBuf>,

    /// Include column headings in hit or summary TSV output.
    #[arg(long, conflicts_with_all = ["json", "count_only"])]
    header: bool,

    /// Output per-primer summary rows.
    #[arg(long, conflicts_with = "count_only")]
    summary: bool,

    /// Output only total number of hits.
    #[arg(long)]
    count_only: bool,

    /// Maximum retained hit rows (default: 1000000). Use summary or count-only for denser scans.
    #[arg(long, conflicts_with_all = ["summary", "count_only"])]
    max_hits: Option<usize>,

    /// Number of worker threads.
    #[arg(long, default_value_t = default_threads(), value_parser = parse_threads)]
    threads: usize,
}

fn parse_threads(value: &str) -> std::result::Result<usize, String> {
    let threads = value
        .parse::<usize>()
        .map_err(|_| "threads must be a positive integer".to_string())?;
    if threads == 0 {
        return Err("threads must be a positive integer".into());
    }
    Ok(threads)
}

fn default_threads() -> usize {
    available_threads()
}

fn available_threads() -> usize {
    std::thread::available_parallelism()
        .map(NonZeroUsize::get)
        .unwrap_or(1)
}

fn emit_result(out: &mut impl Write, scan: &crate::ScanResult, cli: &Cli) -> Result<()> {
    if cli.count_only {
        emit_count(out, scan.total_hits, cli.json)?;
    } else if cli.summary {
        emit_summary(out, &scan.summary, cli.json, cli.header)?;
    } else {
        emit_hits(out, &scan.hits, cli.json, cli.header)?;
    }
    out.flush()?;
    Ok(())
}

fn emit_hits(out: &mut impl Write, hits: &[crate::Hit], as_json: bool, header: bool) -> Result<()> {
    if !as_json
        && hits
            .iter()
            .any(|hit| hit.file.chars().any(char::is_control))
    {
        bail!("TSV cannot represent control characters in reference paths; use --json");
    }
    if header {
        writeln!(
            out,
            "file\tcontig\tprimer\tprimer_len\tstart\tend\tstrand\tmismatches\tmatched"
        )?;
    }
    for hit in hits {
        if as_json {
            writeln!(out, "{}", serde_json::to_string(hit)?)?;
        } else {
            writeln!(
                out,
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                hit.file,
                hit.contig,
                hit.primer,
                hit.primer_len,
                hit.start,
                hit.end,
                hit.strand,
                hit.mismatches,
                hit.matched
            )?;
        }
    }
    Ok(())
}

fn emit_summary(
    out: &mut impl Write,
    summary: &[PrimerSummary],
    as_json: bool,
    header: bool,
) -> Result<()> {
    if header {
        writeln!(
            out,
            "primer\tprimer_len\ttotal_hits\tperfect_hits\tforward_hits\treverse_hits\tcontigs_with_hits"
        )?;
    }
    for row in summary {
        if as_json {
            writeln!(out, "{}", serde_json::to_string(row)?)?;
        } else {
            writeln!(
                out,
                "{}\t{}\t{}\t{}\t{}\t{}\t{}",
                row.primer,
                row.primer_len,
                row.total_hits,
                row.perfect_hits,
                row.forward_hits,
                row.reverse_hits,
                row.contigs_with_hits
            )?;
        }
    }
    Ok(())
}

fn emit_count(out: &mut impl Write, total: u64, as_json: bool) -> Result<()> {
    #[derive(Serialize)]
    struct CountRow {
        total_hits: u64,
    }

    if as_json {
        writeln!(
            out,
            "{}",
            serde_json::to_string(&CountRow { total_hits: total })?
        )?;
    } else {
        writeln!(out, "{total}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tsv_refuses_ambiguous_path_columns_while_ndjson_preserves_them() {
        let hit = crate::Hit {
            file: "fixture\tname.fa".into(),
            contig: "fixture".into(),
            primer: "p".into(),
            primer_len: 1,
            start: 0,
            end: 1,
            strand: '+',
            mismatches: 0,
            matched: "A".into(),
        };
        let mut tsv = Vec::new();
        assert!(emit_hits(&mut tsv, std::slice::from_ref(&hit), false, true).is_err());
        assert!(tsv.is_empty());
        let mut json = Vec::new();
        emit_hits(&mut json, &[hit], true, false).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(value["file"], "fixture\tname.fa");
    }

    #[test]
    fn embedding_api_returns_parse_errors_and_help_without_exiting() {
        let error = try_run_from_args(["primer-scout", "--unknown"]).unwrap_err();
        assert!(error.downcast_ref::<clap::Error>().is_some());
        let help = try_run_from_args(["primer-scout", "--help"]).unwrap_err();
        assert_eq!(
            help.downcast_ref::<clap::Error>().unwrap().kind(),
            clap::error::ErrorKind::DisplayHelp
        );
    }
}
