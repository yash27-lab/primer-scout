use anyhow::{Context, Result, bail};
use flate2::read::MultiGzDecoder;
use rayon::prelude::*;
use serde::Serialize;
use std::collections::HashSet;
use std::env;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

pub mod cli;
pub mod console;
mod output_file;
pub mod splash;
pub mod update;

const DEFAULT_MAX_PRIMER_FILE_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_MAX_PRIMER_LINE_BYTES: usize = 32 * 1024;
const DEFAULT_MAX_PRIMER_BASES: usize = 32 * 1024;
const DEFAULT_MAX_FASTA_LINE_BYTES: usize = 8 * 1024 * 1024;
const DEFAULT_MAX_CONTIG_BASES: usize = 250_000_000;

#[derive(Debug, Clone)]
pub struct Primer {
    pub name: String,
    pub sequence: String,
    pub reverse_complement: String,
    masks: Vec<u8>,
    reverse_masks: Vec<u8>,
    is_palindromic: bool,
}

impl Primer {
    pub fn len(&self) -> usize {
        self.sequence.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sequence.is_empty()
    }

    /// Revalidates public fields against the masks created by the constructor.
    pub fn validate(&self) -> Result<()> {
        validate_identifier(&self.name, "primer")?;
        if self.is_empty() {
            bail!("primer '{}' has zero length", self.name);
        }
        let limit = read_limit_from_env("PRIMER_SCOUT_MAX_PRIMER_BASES", DEFAULT_MAX_PRIMER_BASES);
        if self.len() > limit {
            bail!(
                "primer '{}' exceeds safety limit of {limit} bases",
                self.name
            );
        }
        let consistent = self.sequence.len() == self.masks.len()
            && self.sequence.len() == self.reverse_complement.len()
            && self.sequence.len() == self.reverse_masks.len()
            && self.sequence.bytes().zip(&self.masks).all(|(base, &mask)| {
                normalize_base(base) == base && iupac_mask(base) == Some(mask)
            })
            && self
                .sequence
                .bytes()
                .rev()
                .zip(self.reverse_complement.bytes())
                .all(|(base, reverse)| complement_base(base) == Some(reverse))
            && self
                .reverse_complement
                .bytes()
                .zip(&self.reverse_masks)
                .all(|(base, &mask)| iupac_mask(base) == Some(mask))
            && self.is_palindromic == (self.sequence == self.reverse_complement);
        if !consistent {
            bail!(
                "primer '{}' has inconsistent cached data; rebuild it with Primer::from_name_and_sequence",
                self.name
            );
        }
        Ok(())
    }

    pub fn from_name_and_sequence(name: impl Into<String>, sequence: &str) -> Result<Self> {
        let name = name.into();
        validate_identifier(&name, "primer")?;
        let normalized = normalize_query(sequence)?;
        if normalized.is_empty() {
            bail!("primer sequence must not be empty");
        }

        let reverse_complement = reverse_complement(&normalized)?;
        let masks = to_masks(&normalized)?;
        let reverse_masks = to_masks(&reverse_complement)?;

        Ok(Self {
            name,
            sequence: normalized.clone(),
            reverse_complement: reverse_complement.clone(),
            masks,
            reverse_masks,
            is_palindromic: normalized == reverse_complement,
        })
    }
}

#[derive(Debug, Clone)]
pub struct ScanOptions {
    pub max_mismatches: usize,
    pub scan_reverse_complement: bool,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            max_mismatches: 0,
            scan_reverse_complement: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanDetail {
    Hits,
    Summary,
}

/// Controls how reference symbols are interpreted without changing query normalization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReferencePolicy {
    /// Preserve the existing IUPAC intersection rule and treat unknown ASCII symbols as N.
    #[default]
    Compatible,
    /// Reject reference symbols outside the supported IUPAC alphabet.
    Strict,
    /// Count non-concrete reference symbols as mismatches.
    Concrete,
}

/// Controls which result rows are retained and optionally bounds detailed hits.
/// Aggregate scans never allocate hit rows and are not subject to the collection limit.
#[derive(Debug, Clone)]
pub struct ScanSettings {
    pub detail: ScanDetail,
    pub max_hits: Option<usize>,
    pub reference_policy: ReferencePolicy,
}

impl Default for ScanSettings {
    fn default() -> Self {
        Self {
            detail: ScanDetail::Hits,
            max_hits: None,
            reference_policy: ReferencePolicy::Compatible,
        }
    }
}

enum HitBudget {
    Unlimited,
    Limited {
        limit: usize,
        remaining: AtomicUsize,
    },
}

impl HitBudget {
    fn new(limit: Option<usize>) -> Self {
        match limit {
            Some(limit) => Self::Limited {
                limit,
                remaining: AtomicUsize::new(limit),
            },
            None => Self::Unlimited,
        }
    }
    fn reserve(&self) -> Result<()> {
        if let Self::Limited { limit, remaining } = self {
            let mut left = remaining.load(Ordering::Relaxed);
            loop {
                let Some(next) = left.checked_sub(1) else {
                    bail!(
                        "hit collection limit of {limit} exceeded; use a summary-only scan or raise the limit"
                    );
                };
                match remaining.compare_exchange_weak(
                    left,
                    next,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(observed) => left = observed,
                }
            }
        }
        Ok(())
    }
}

struct ScanRun<'a> {
    options: &'a ScanOptions,
    detail: ScanDetail,
    budget: HitBudget,
    reference_policy: ReferencePolicy,
}

#[derive(Debug, Clone, Serialize)]
pub struct Hit {
    pub file: String,
    pub contig: String,
    pub primer: String,
    pub primer_len: usize,
    pub start: usize,
    pub end: usize,
    pub strand: char,
    pub mismatches: usize,
    pub matched: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PrimerSummary {
    pub primer: String,
    pub primer_len: usize,
    pub total_hits: u64,
    pub perfect_hits: u64,
    pub forward_hits: u64,
    pub reverse_hits: u64,
    pub contigs_with_hits: u64,
}

#[derive(Debug, Clone)]
pub struct ScanResult {
    pub hits: Vec<Hit>,
    pub summary: Vec<PrimerSummary>,
    pub total_hits: u64,
}

pub fn load_primers(path: &Path) -> Result<Vec<Primer>> {
    let mut reader = open_reader(path)?;
    let mut line = Vec::new();
    let mut primers = Vec::new();
    let mut names = HashSet::new();
    let mut delimiter: Option<char> = None;
    let mut row_index = 0usize;
    let mut line_index = 0usize;
    let max_file_bytes = read_limit_from_env(
        "PRIMER_SCOUT_MAX_PRIMER_FILE_BYTES",
        DEFAULT_MAX_PRIMER_FILE_BYTES,
    );
    let max_line_bytes = read_limit_from_env(
        "PRIMER_SCOUT_MAX_PRIMER_LINE_BYTES",
        DEFAULT_MAX_PRIMER_LINE_BYTES,
    );
    let mut total_bytes = 0usize;

    loop {
        line.clear();
        let read_bytes = read_line_bounded(
            reader.as_mut(),
            &mut line,
            max_line_bytes.min(max_file_bytes.saturating_sub(total_bytes)),
        )
        .with_context(|| format!("failed reading primer file '{}'", path.display()))?;
        if read_bytes == 0 {
            break;
        }
        line_index += 1;
        total_bytes = total_bytes.saturating_add(read_bytes);
        if total_bytes > max_file_bytes {
            bail!(
                "primer file '{}' exceeds safety limit of {} bytes (override with PRIMER_SCOUT_MAX_PRIMER_FILE_BYTES)",
                path.display(),
                max_file_bytes
            );
        }
        if read_bytes > max_line_bytes {
            bail!(
                "primer line in '{}' exceeds safety limit of {} bytes (override with PRIMER_SCOUT_MAX_PRIMER_LINE_BYTES)",
                path.display(),
                max_line_bytes
            );
        }

        let text = std::str::from_utf8(&line).with_context(|| {
            format!(
                "invalid UTF-8 at line {} in '{}'",
                line_index,
                path.display()
            )
        })?;
        let raw = if line_index == 1 {
            text.strip_prefix('\u{feff}').unwrap_or(text)
        } else {
            text
        };
        let trimmed = raw.trim_end_matches(['\n', '\r']).trim_matches(' ');
        if trimmed.trim().is_empty() || trimmed.trim_start().starts_with('#') {
            continue;
        }

        let detected = infer_delimiter(trimmed);
        if let (Some(expected), Some(actual)) = (delimiter, detected)
            && expected != actual
        {
            bail!(
                "mixed primer delimiters at line {} in '{}'",
                line_index,
                path.display()
            );
        }
        if delimiter.is_none() {
            delimiter = detected;
        }
        let del = delimiter.unwrap_or(',');
        let parts = parse_panel_row(trimmed, del).with_context(|| {
            format!(
                "invalid primer row at line {} in '{}'",
                line_index,
                path.display()
            )
        })?;
        row_index += 1;
        if parts.len() > 2 {
            bail!(
                "expected one sequence column or two name/sequence columns at line {} in '{}'",
                line_index,
                path.display()
            );
        }

        let (name_raw, seq_raw) = if parts.len() >= 2 {
            (parts[0].as_str(), parts[1].as_str())
        } else {
            ("", parts[0].as_str())
        };

        if row_index == 1 && is_header(name_raw, seq_raw) {
            continue;
        }

        let name = if name_raw.is_empty() {
            format!("primer_{:04}", primers.len() + 1)
        } else {
            name_raw.to_string()
        };
        if !names.insert(name.clone()) {
            bail!(
                "duplicate primer name '{}' at line {} in '{}'",
                name,
                line_index,
                path.display()
            );
        }
        let primer = Primer::from_name_and_sequence(name, seq_raw).with_context(|| {
            format!(
                "invalid primer sequence at line {} in '{}'",
                line_index,
                path.display()
            )
        })?;
        primers.push(primer);
    }

    if primers.is_empty() {
        bail!("no primers found in '{}'", path.display());
    }

    Ok(primers)
}

pub fn scan_references(
    references: &[PathBuf],
    primers: &[Primer],
    options: &ScanOptions,
) -> Result<ScanResult> {
    scan_references_with_settings(references, primers, options, &ScanSettings::default())
}

/// Aggregate all references without storing individual matching windows.
pub fn scan_references_summary(
    references: &[PathBuf],
    primers: &[Primer],
    options: &ScanOptions,
) -> Result<ScanResult> {
    scan_references_with_settings(
        references,
        primers,
        options,
        &ScanSettings {
            detail: ScanDetail::Summary,
            ..ScanSettings::default()
        },
    )
}

pub fn scan_references_with_settings(
    references: &[PathBuf],
    primers: &[Primer],
    options: &ScanOptions,
    settings: &ScanSettings,
) -> Result<ScanResult> {
    if references.is_empty() {
        bail!("no reference files supplied");
    }
    if primers.is_empty() {
        bail!("no primers supplied");
    }

    validate_primers(primers)?;
    validate_reference_paths(references)?;
    let mut merged_hits = Vec::new();
    let mut summary_acc = vec![SummaryAccumulator::default(); primers.len()];
    let mut total_hits = 0u64;

    let run = ScanRun {
        options,
        detail: settings.detail,
        budget: HitBudget::new(settings.max_hits),
        reference_policy: settings.reference_policy,
    };
    for reference in references {
        let file_result = scan_reference_file(reference, primers, &run)?;
        total_hits += file_result.total_hits;
        merged_hits.extend(file_result.hits);

        for (acc, delta) in summary_acc.iter_mut().zip(&file_result.summary) {
            acc.merge(delta);
        }
    }

    sort_hits(&mut merged_hits);

    let mut summary = primers
        .iter()
        .zip(summary_acc)
        .map(|(primer, acc)| PrimerSummary {
            primer: primer.name.clone(),
            primer_len: primer.len(),
            total_hits: acc.total_hits,
            perfect_hits: acc.perfect_hits,
            forward_hits: acc.forward_hits,
            reverse_hits: acc.reverse_hits,
            contigs_with_hits: acc.contigs_with_hits,
        })
        .collect::<Vec<_>>();

    summary.sort_by(|a, b| a.primer.cmp(&b.primer));

    Ok(ScanResult {
        hits: merged_hits,
        summary,
        total_hits,
    })
}

pub fn scan_sequence(
    sequence: &str,
    contig_name: &str,
    primers: &[Primer],
    options: &ScanOptions,
) -> Result<ScanResult> {
    scan_sequence_with_settings(
        sequence,
        contig_name,
        primers,
        options,
        &ScanSettings::default(),
    )
}

/// Scan a sequence without retaining individual hit rows. The summary and total
/// are identical to the detailed scan; `hits` is empty.
pub fn scan_sequence_summary(
    sequence: &str,
    contig_name: &str,
    primers: &[Primer],
    options: &ScanOptions,
) -> Result<ScanResult> {
    scan_sequence_with_settings(
        sequence,
        contig_name,
        primers,
        options,
        &ScanSettings {
            detail: ScanDetail::Summary,
            ..ScanSettings::default()
        },
    )
}

pub fn scan_sequence_with_settings(
    sequence: &str,
    contig_name: &str,
    primers: &[Primer],
    options: &ScanOptions,
    settings: &ScanSettings,
) -> Result<ScanResult> {
    if primers.is_empty() {
        bail!("no primers supplied");
    }
    validate_primers(primers)?;
    validate_identifier(contig_name, "contig")?;
    let max_contig_bases =
        read_limit_from_env("PRIMER_SCOUT_MAX_CONTIG_BASES", DEFAULT_MAX_CONTIG_BASES);
    if sequence.len() > max_contig_bases {
        bail!(
            "input sequence '{}' exceeds safety limit of {} bases (override with PRIMER_SCOUT_MAX_CONTIG_BASES)",
            contig_name,
            max_contig_bases
        );
    }

    let run = ScanRun {
        options,
        detail: settings.detail,
        budget: HitBudget::new(settings.max_hits),
        reference_policy: settings.reference_policy,
    };
    let mut contig = scan_contig("in-memory", contig_name, sequence, primers, &run)?;
    sort_hits(&mut contig.hits);

    let mut summary = primers
        .iter()
        .zip(contig.summary)
        .map(|(primer, acc)| PrimerSummary {
            primer: primer.name.clone(),
            primer_len: primer.len(),
            total_hits: acc.total_hits,
            perfect_hits: acc.perfect_hits,
            forward_hits: acc.forward_hits,
            reverse_hits: acc.reverse_hits,
            contigs_with_hits: acc.contigs_with_hits,
        })
        .collect::<Vec<_>>();
    summary.sort_by(|a, b| a.primer.cmp(&b.primer));

    Ok(ScanResult {
        hits: contig.hits,
        summary,
        total_hits: contig.total_hits,
    })
}

fn sort_hits(hits: &mut [Hit]) {
    hits.sort_by(|a, b| {
        (
            &a.file,
            &a.contig,
            &a.primer,
            a.start,
            a.strand,
            a.mismatches,
        )
            .cmp(&(
                &b.file,
                &b.contig,
                &b.primer,
                b.start,
                b.strand,
                b.mismatches,
            ))
    });
}

fn scan_reference_file(
    reference: &Path,
    primers: &[Primer],
    run: &ScanRun<'_>,
) -> Result<FileScanResult> {
    let mut reader = open_reader(reference)?;
    let file_name = reference.display().to_string();
    let mut line = Vec::new();
    let mut line_index = 0usize;
    let mut contig_name: Option<String> = None;
    let mut saw_record = false;
    let mut contig_names = HashSet::new();
    let mut sequence = String::new();
    let mut collected_hits = Vec::new();
    let mut summary_acc = vec![SummaryAccumulator::default(); primers.len()];
    let mut total_hits = 0u64;
    let max_contig_bases =
        read_limit_from_env("PRIMER_SCOUT_MAX_CONTIG_BASES", DEFAULT_MAX_CONTIG_BASES);
    let max_fasta_line_bytes = read_limit_from_env(
        "PRIMER_SCOUT_MAX_FASTA_LINE_BYTES",
        DEFAULT_MAX_FASTA_LINE_BYTES,
    );

    loop {
        line.clear();
        let read_bytes = read_line_bounded(reader.as_mut(), &mut line, max_fasta_line_bytes)
            .with_context(|| format!("failed reading reference '{}'", reference.display()))?;
        if read_bytes == 0 {
            break;
        }
        line_index += 1;
        if read_bytes > max_fasta_line_bytes {
            bail!(
                "FASTA line in '{}' exceeds safety limit of {} bytes (override with PRIMER_SCOUT_MAX_FASTA_LINE_BYTES)",
                reference.display(),
                max_fasta_line_bytes
            );
        }

        let text = std::str::from_utf8(&line).with_context(|| {
            format!(
                "invalid UTF-8 at line {} in '{}'",
                line_index,
                reference.display()
            )
        })?;
        let raw = if line_index == 1 {
            text.strip_prefix('\u{feff}').unwrap_or(text)
        } else {
            text
        };
        let trimmed = raw.trim_end_matches(['\n', '\r']).trim();
        if let Some(header) = trimmed.strip_prefix('>') {
            let name = parse_contig_name(header).with_context(|| {
                format!(
                    "invalid FASTA header at line {} in '{}'",
                    line_index,
                    reference.display()
                )
            })?;
            if !contig_names.insert(name.clone()) {
                bail!(
                    "duplicate FASTA contig '{}' at line {} in '{}'",
                    name,
                    line_index,
                    reference.display()
                );
            }
            saw_record = true;
            if let Some(current_contig) = contig_name.take() {
                let contig_result =
                    scan_contig(&file_name, &current_contig, &sequence, primers, run)?;
                total_hits += contig_result.total_hits;
                collected_hits.extend(contig_result.hits);
                for (acc, delta) in summary_acc.iter_mut().zip(&contig_result.summary) {
                    acc.merge(delta);
                }
                sequence.clear();
            }
            contig_name = Some(name);
        } else if !trimmed.is_empty() {
            if contig_name.is_none() {
                bail!(
                    "invalid FASTA '{}': found sequence before header",
                    reference.display()
                );
            }
            let next_len = sequence.len().saturating_add(trimmed.len());
            if next_len > max_contig_bases {
                bail!(
                    "contig '{}' in '{}' exceeds safety limit of {} bases (override with PRIMER_SCOUT_MAX_CONTIG_BASES)",
                    contig_name.as_deref().unwrap_or("unknown_contig"),
                    reference.display(),
                    max_contig_bases
                );
            }
            sequence.push_str(trimmed);
        }
    }

    if let Some(current_contig) = contig_name {
        let contig_result = scan_contig(&file_name, &current_contig, &sequence, primers, run)?;
        total_hits += contig_result.total_hits;
        collected_hits.extend(contig_result.hits);
        for (acc, delta) in summary_acc.iter_mut().zip(&contig_result.summary) {
            acc.merge(delta);
        }
    }

    if !saw_record {
        bail!(
            "reference '{}' contains no FASTA records",
            reference.display()
        );
    }
    Ok(FileScanResult {
        hits: collected_hits,
        summary: summary_acc,
        total_hits,
    })
}

fn scan_contig(
    file_name: &str,
    contig_name: &str,
    sequence: &str,
    primers: &[Primer],
    run: &ScanRun<'_>,
) -> Result<ContigScanResult> {
    if !sequence.is_ascii() || sequence.bytes().any(|base| base.is_ascii_control()) {
        bail!(
            "reference contig '{}' in '{}' contains non-ASCII or control characters",
            contig_name,
            file_name
        );
    }
    let sequence_bytes: Option<Vec<u8>> =
        (run.detail == ScanDetail::Hits).then(|| sequence.bytes().map(normalize_base).collect());
    let sequence_masks = reference_masks(sequence, run.reference_policy)
        .with_context(|| format!("invalid reference contig '{contig_name}' in '{file_name}'"))?;

    if sequence_masks.is_empty() {
        return Ok(ContigScanResult {
            hits: Vec::new(),
            summary: vec![SummaryAccumulator::default(); primers.len()],
            total_hits: 0,
        });
    }

    let per_primer = primers
        .par_iter()
        .enumerate()
        .map(|(idx, primer)| {
            scan_primer_in_contig(
                file_name,
                contig_name,
                sequence_bytes.as_deref(),
                &sequence_masks,
                primer,
                idx,
                run,
            )
        })
        .collect::<Result<Vec<_>>>()?;

    let mut hits = Vec::new();
    let mut summary = vec![SummaryAccumulator::default(); primers.len()];
    let mut total_hits = 0u64;

    for primer_result in per_primer {
        total_hits += primer_result.summary.total_hits;
        summary[primer_result.primer_index] = primer_result.summary;
        hits.extend(primer_result.hits);
    }

    Ok(ContigScanResult {
        hits,
        summary,
        total_hits,
    })
}

fn scan_primer_in_contig(
    file_name: &str,
    contig_name: &str,
    sequence_bytes: Option<&[u8]>,
    sequence_masks: &[u8],
    primer: &Primer,
    primer_index: usize,
    run: &ScanRun<'_>,
) -> Result<PerPrimerContigResult> {
    if primer.is_empty() {
        bail!("primer '{}' has zero length", primer.name);
    }
    if sequence_masks.len() < primer.len() {
        return Ok(PerPrimerContigResult {
            primer_index,
            hits: Vec::new(),
            summary: SummaryAccumulator::default(),
        });
    }

    let mut summary = SummaryAccumulator::default();
    let mut hits = Vec::new();

    scan_orientation(
        sequence_bytes,
        sequence_masks,
        primer,
        &primer.masks,
        '+',
        run.options.max_mismatches,
        file_name,
        contig_name,
        &mut summary,
        &mut hits,
        &run.budget,
    )?;

    if run.options.scan_reverse_complement && !primer.is_palindromic {
        scan_orientation(
            sequence_bytes,
            sequence_masks,
            primer,
            &primer.reverse_masks,
            '-',
            run.options.max_mismatches,
            file_name,
            contig_name,
            &mut summary,
            &mut hits,
            &run.budget,
        )?;
    }

    if summary.total_hits > 0 {
        summary.contigs_with_hits = 1;
    }

    Ok(PerPrimerContigResult {
        primer_index,
        hits,
        summary,
    })
}

#[allow(clippy::too_many_arguments)]
fn scan_orientation(
    sequence_bytes: Option<&[u8]>,
    sequence_masks: &[u8],
    primer: &Primer,
    query_masks: &[u8],
    strand: char,
    max_mismatches: usize,
    file_name: &str,
    contig_name: &str,
    summary: &mut SummaryAccumulator,
    hits: &mut Vec<Hit>,
    budget: &HitBudget,
) -> Result<()> {
    for (start, window) in sequence_masks.windows(query_masks.len()).enumerate() {
        if let Some(mismatches) = window_mismatches(query_masks, window, max_mismatches) {
            summary.total_hits += 1;
            if mismatches == 0 {
                summary.perfect_hits += 1;
            }
            if strand == '+' {
                summary.forward_hits += 1;
            } else {
                summary.reverse_hits += 1;
            }

            if let Some(bytes) = sequence_bytes {
                budget.reserve()?;
                hits.push(Hit {
                    file: file_name.to_string(),
                    contig: contig_name.to_string(),
                    primer: primer.name.clone(),
                    primer_len: primer.len(),
                    start,
                    end: start + primer.len(),
                    strand,
                    mismatches,
                    matched: String::from_utf8_lossy(&bytes[start..start + primer.len()])
                        .to_string(),
                });
            }
        }
    }
    Ok(())
}

fn window_mismatches(query: &[u8], window: &[u8], limit: usize) -> Option<usize> {
    if limit == 0 {
        return query
            .iter()
            .zip(window)
            .all(|(&q, &r)| q & r != 0)
            .then_some(0);
    }
    let mut mismatches = 0;
    for (&query_mask, &reference_mask) in query.iter().zip(window) {
        if query_mask & reference_mask == 0 {
            mismatches += 1;
            if mismatches > limit {
                return None;
            }
        }
    }
    Some(mismatches)
}

#[derive(Debug, Default, Clone)]
struct SummaryAccumulator {
    total_hits: u64,
    perfect_hits: u64,
    forward_hits: u64,
    reverse_hits: u64,
    contigs_with_hits: u64,
}

impl SummaryAccumulator {
    fn merge(&mut self, other: &SummaryAccumulator) {
        self.total_hits += other.total_hits;
        self.perfect_hits += other.perfect_hits;
        self.forward_hits += other.forward_hits;
        self.reverse_hits += other.reverse_hits;
        self.contigs_with_hits += other.contigs_with_hits;
    }
}

#[derive(Debug)]
struct FileScanResult {
    hits: Vec<Hit>,
    summary: Vec<SummaryAccumulator>,
    total_hits: u64,
}

#[derive(Debug)]
struct ContigScanResult {
    hits: Vec<Hit>,
    summary: Vec<SummaryAccumulator>,
    total_hits: u64,
}

#[derive(Debug)]
struct PerPrimerContigResult {
    primer_index: usize,
    hits: Vec<Hit>,
    summary: SummaryAccumulator,
}

fn validate_primers(primers: &[Primer]) -> Result<()> {
    let mut names = HashSet::new();
    for primer in primers {
        primer.validate()?;
        if !names.insert(primer.name.as_str()) {
            bail!("duplicate primer name '{}'", primer.name);
        }
    }
    Ok(())
}

fn validate_reference_paths(references: &[PathBuf]) -> Result<()> {
    let mut seen = HashSet::new();
    for reference in references {
        let resolved = std::fs::canonicalize(reference)
            .with_context(|| format!("cannot resolve reference '{}'", reference.display()))?;
        if !seen.insert(resolved) {
            bail!("duplicate reference input '{}'", reference.display());
        }
    }
    Ok(())
}

fn parse_contig_name(header: &str) -> Result<String> {
    let name = header
        .split_whitespace()
        .next()
        .context("FASTA header must contain a contig identifier")?;
    validate_identifier(name, "contig")?;
    Ok(name.to_string())
}

fn open_reader(path: &Path) -> Result<Box<dyn BufRead + Send>> {
    let metadata = std::fs::metadata(path)
        .with_context(|| format!("failed to open input '{}'", path.display()))?;
    if !metadata.is_file() {
        bail!("input '{}' is not a regular file", path.display());
    }
    let file =
        File::open(path).with_context(|| format!("failed to open input '{}'", path.display()))?;
    if !file.metadata()?.is_file() {
        bail!("input '{}' is not a regular file", path.display());
    }
    let mut reader = BufReader::new(file);
    let gzip_magic = reader
        .fill_buf()
        .with_context(|| format!("failed reading input '{}'", path.display()))?
        .starts_with(&[0x1f, 0x8b]);
    let is_gz = path
        .extension()
        .and_then(|x| x.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("gz"))
        .unwrap_or(false);

    if is_gz || gzip_magic {
        Ok(Box::new(BufReader::new(MultiGzDecoder::new(reader))))
    } else {
        Ok(Box::new(reader))
    }
}

fn read_line_bounded(
    reader: &mut dyn BufRead,
    line: &mut Vec<u8>,
    limit: usize,
) -> std::io::Result<usize> {
    reader
        .take(limit.saturating_add(1) as u64)
        .read_until(b'\n', line)
}

fn parse_panel_row(line: &str, delimiter: char) -> Result<Vec<String>> {
    let mut chars = line.chars().peekable();
    let mut fields = Vec::new();
    loop {
        while chars
            .peek()
            .is_some_and(|ch| ch.is_whitespace() && *ch != delimiter)
        {
            chars.next();
        }
        let mut value = String::new();
        if chars.peek() == Some(&'"') {
            chars.next();
            let mut closed = false;
            while let Some(ch) = chars.next() {
                if ch == '"' {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                        value.push('"');
                    } else {
                        closed = true;
                        break;
                    }
                } else {
                    value.push(ch);
                }
            }
            if !closed {
                bail!("unterminated quoted field");
            }
            while chars
                .peek()
                .is_some_and(|ch| ch.is_whitespace() && *ch != delimiter)
            {
                chars.next();
            }
            if chars.peek().is_some_and(|ch| *ch != delimiter) {
                bail!("unexpected text after quoted field");
            }
        } else {
            while let Some(&ch) = chars.peek() {
                if ch == delimiter {
                    break;
                }
                if ch == '"' {
                    bail!("quote in unquoted field");
                }
                value.push(ch);
                chars.next();
            }
        }
        fields.push(value.trim().to_string());
        if chars.next().is_none() {
            break;
        }
    }
    Ok(fields)
}

fn infer_delimiter(line: &str) -> Option<char> {
    let mut quoted = false;
    let mut comma = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '"' {
            if quoted && chars.peek() == Some(&'"') {
                chars.next();
            } else {
                quoted = !quoted;
            }
        } else if !quoted {
            if ch == '\t' {
                return Some('\t');
            }
            if ch == ',' {
                comma = true;
            }
        }
    }
    comma.then_some(',')
}

fn read_limit_from_env(name: &str, default: usize) -> usize {
    env::var(name)
        .ok()
        .as_deref()
        .and_then(parse_positive_usize)
        .unwrap_or(default)
}

fn parse_positive_usize(value: &str) -> Option<usize> {
    value
        .trim()
        .parse::<usize>()
        .ok()
        .filter(|parsed| *parsed > 0)
}

fn is_header(name: &str, sequence: &str) -> bool {
    let left = name.to_ascii_lowercase();
    let right = sequence.to_ascii_lowercase();
    (left.is_empty() || left == "name" || left == "primer" || left == "id")
        && (right == "sequence" || right == "primer" || right == "seq")
}

fn validate_identifier(name: &str, kind: &str) -> Result<()> {
    if name.trim().is_empty() {
        bail!("{kind} name must not be empty");
    }
    if name.chars().any(char::is_control) {
        bail!("{kind} name must not contain control characters");
    }
    Ok(())
}

fn normalize_query(raw: &str) -> Result<String> {
    let limit = read_limit_from_env("PRIMER_SCOUT_MAX_PRIMER_BASES", DEFAULT_MAX_PRIMER_BASES);
    normalize_query_with_limit(raw, limit)
}

fn normalize_query_with_limit(raw: &str, limit: usize) -> Result<String> {
    let mut normalized = String::with_capacity(raw.len().min(limit));
    for ch in raw.chars() {
        if ch.is_whitespace() {
            continue;
        }
        if !ch.is_ascii() {
            bail!("unsupported non-ASCII base '{ch}' in primer sequence");
        }
        let c = normalize_base(ch as u8) as char;
        if iupac_mask(c as u8).is_none() {
            bail!("unsupported base '{ch}' in primer sequence");
        }
        if normalized.len() == limit {
            bail!(
                "primer exceeds safety limit of {limit} bases (override with PRIMER_SCOUT_MAX_PRIMER_BASES)"
            );
        }
        normalized.push(c);
    }
    Ok(normalized)
}

fn reverse_complement(sequence: &str) -> Result<String> {
    let mut out = String::with_capacity(sequence.len());
    for ch in sequence.bytes().rev() {
        let comp = complement_base(ch)
            .with_context(|| format!("unsupported base '{}' for reverse complement", ch as char))?;
        out.push(comp as char);
    }
    Ok(out)
}

fn to_masks(sequence: &str) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(sequence.len());
    for ch in sequence.bytes() {
        out.push(
            iupac_mask(ch)
                .with_context(|| format!("unsupported base '{}' in primer", ch as char))?,
        );
    }
    Ok(out)
}

fn normalize_base(base: u8) -> u8 {
    match base {
        b'u' | b'U' => b'T',
        _ => base.to_ascii_uppercase(),
    }
}

fn reference_masks(sequence: &str, policy: ReferencePolicy) -> Result<Vec<u8>> {
    sequence
        .bytes()
        .enumerate()
        .map(|(offset, base)| {
            let mask = iupac_mask(base);
            match policy {
                ReferencePolicy::Compatible => Ok(mask.unwrap_or(0b1111)),
                ReferencePolicy::Strict => mask.with_context(|| {
                    format!(
                        "unsupported reference base '{}' at offset {offset}",
                        base as char
                    )
                }),
                ReferencePolicy::Concrete => {
                    Ok(mask.filter(|value| value.is_power_of_two()).unwrap_or(0))
                }
            }
        })
        .collect()
}

fn complement_base(base: u8) -> Option<u8> {
    match normalize_base(base) {
        b'A' => Some(b'T'),
        b'C' => Some(b'G'),
        b'G' => Some(b'C'),
        b'T' => Some(b'A'),
        b'R' => Some(b'Y'),
        b'Y' => Some(b'R'),
        b'S' => Some(b'S'),
        b'W' => Some(b'W'),
        b'K' => Some(b'M'),
        b'M' => Some(b'K'),
        b'B' => Some(b'V'),
        b'D' => Some(b'H'),
        b'H' => Some(b'D'),
        b'V' => Some(b'B'),
        b'N' => Some(b'N'),
        _ => None,
    }
}

fn iupac_mask(base: u8) -> Option<u8> {
    match normalize_base(base) {
        b'A' => Some(0b0001),
        b'C' => Some(0b0010),
        b'G' => Some(0b0100),
        b'T' => Some(0b1000),
        b'R' => Some(0b0101),
        b'Y' => Some(0b1010),
        b'S' => Some(0b0110),
        b'W' => Some(0b1001),
        b'K' => Some(0b1100),
        b'M' => Some(0b0011),
        b'B' => Some(0b1110),
        b'D' => Some(0b1101),
        b'H' => Some(0b1011),
        b'V' => Some(0b0111),
        b'N' => Some(0b1111),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    static NEXT_FIXTURE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    fn tmp_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock should be after unix epoch")
            .as_nanos();
        let id = NEXT_FIXTURE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let pid = std::process::id();
        std::env::temp_dir().join(format!("primer_scout_{pid}_{nanos}_{id}_{name}"))
    }

    #[test]
    fn window_mismatch_paths_match_naive_counts() {
        let masks = [1, 2, 4, 8, 3, 15, 0];
        for &first in &masks {
            for &second in &masks {
                let query = [1, 3, 8];
                let reference = [first, second, 4];
                let expected = query
                    .iter()
                    .zip(reference)
                    .filter(|(q, r)| **q & *r == 0)
                    .count();
                for limit in 0..=3 {
                    assert_eq!(
                        window_mismatches(&query, &reference, limit),
                        (expected <= limit).then_some(expected)
                    );
                }
            }
        }
    }

    #[test]
    fn reverse_complement_handles_iupac() {
        let rc = reverse_complement("ATGCRY").expect("reverse complement should work");
        assert_eq!(rc, "RYGCAT");
    }

    #[test]
    fn load_primers_with_header_and_tab() {
        let file = tmp_path("primers.tsv");
        {
            let mut f = std::fs::File::create(&file).expect("create file");
            writeln!(f, "name\tsequence").expect("write header");
            writeln!(f, "p1\tATGC").expect("write primer p1");
            writeln!(f, "p2\tTTRA").expect("write primer p2");
        }
        let primers = load_primers(&file).expect("load primers");
        assert_eq!(primers.len(), 2);
        assert_eq!(primers[0].name, "p1");
        assert_eq!(primers[0].sequence, "ATGC");
        assert_eq!(primers[1].reverse_complement, "TYAA");
        std::fs::remove_file(file).expect("remove tmp file");
    }

    #[test]
    fn scan_finds_forward_and_reverse_hits() {
        let reference = tmp_path("ref.fa");
        let primers_file = tmp_path("primers.tsv");
        {
            let mut rf = std::fs::File::create(&reference).expect("create reference");
            writeln!(rf, ">chr1").expect("write header");
            writeln!(rf, "TTTATGCCCGGCATTT").expect("write sequence");
        }
        {
            let mut pf = std::fs::File::create(&primers_file).expect("create primers");
            writeln!(pf, "name\tsequence").expect("write header");
            writeln!(pf, "p1\tATGC").expect("write primer");
        }

        let primers = load_primers(&primers_file).expect("load primers");
        let result = scan_references(
            std::slice::from_ref(&reference),
            &primers,
            &ScanOptions {
                max_mismatches: 0,
                scan_reverse_complement: true,
            },
        )
        .expect("scan references");

        assert_eq!(result.total_hits, 2);
        assert_eq!(result.hits.len(), 2);
        let forward = result
            .hits
            .iter()
            .find(|h| h.strand == '+')
            .expect("forward hit");
        assert_eq!(forward.start, 3);
        let reverse = result
            .hits
            .iter()
            .find(|h| h.strand == '-')
            .expect("reverse hit");
        assert_eq!(reverse.start, 10);

        std::fs::remove_file(reference).expect("remove ref");
        std::fs::remove_file(primers_file).expect("remove primers");
    }

    #[test]
    fn mismatch_threshold_is_respected() {
        let primer = Primer {
            name: "p".to_string(),
            sequence: "ATGC".to_string(),
            reverse_complement: "GCAT".to_string(),
            masks: vec![0b0001, 0b1000, 0b0100, 0b0010],
            reverse_masks: vec![0b0100, 0b0010, 0b0001, 0b1000],
            is_palindromic: false,
        };

        let result = scan_contig(
            "ref.fa",
            "chr1",
            "ATGT",
            &[primer],
            &ScanRun {
                options: &ScanOptions {
                    max_mismatches: 1,
                    scan_reverse_complement: false,
                },
                detail: ScanDetail::Hits,
                budget: HitBudget::new(None),
                reference_policy: ReferencePolicy::Compatible,
            },
        )
        .expect("scan contig");

        assert_eq!(result.total_hits, 1);
        assert_eq!(result.hits[0].mismatches, 1);
    }

    #[test]
    fn parse_positive_usize_rejects_non_positive_values() {
        assert_eq!(parse_positive_usize("32"), Some(32));
        assert_eq!(parse_positive_usize("  1 "), Some(1));
        assert_eq!(parse_positive_usize("0"), None);
        assert_eq!(parse_positive_usize("-1"), None);
        assert_eq!(parse_positive_usize("abc"), None);
    }

    #[test]
    fn iupac_ambiguous_primer_matches_multiple_bases() {
        // Y matches C or T, so "TGYA" should hit both "TGCA" and "TGTA".
        let primer = Primer::from_name_and_sequence("p", "TGYA").expect("build primer");
        let result = scan_sequence(
            "TGCATGTA",
            "chr1",
            std::slice::from_ref(&primer),
            &ScanOptions {
                max_mismatches: 0,
                scan_reverse_complement: false,
            },
        )
        .expect("scan");

        assert_eq!(result.total_hits, 2);
        let starts: Vec<usize> = result.hits.iter().map(|h| h.start).collect();
        assert_eq!(starts, vec![0, 4]);
        assert!(result.hits.iter().all(|h| h.mismatches == 0));
    }

    #[test]
    fn no_revcomp_reports_only_forward_hits() {
        // "GCAT" is the reverse complement of the primer "ATGC".
        let primer = Primer::from_name_and_sequence("p", "ATGC").expect("build primer");
        let reference = "ATGCAAAAGCAT";

        let with_rc = scan_sequence(
            reference,
            "chr1",
            std::slice::from_ref(&primer),
            &ScanOptions {
                max_mismatches: 0,
                scan_reverse_complement: true,
            },
        )
        .expect("scan with revcomp");
        assert_eq!(with_rc.total_hits, 2);

        let without_rc = scan_sequence(
            reference,
            "chr1",
            std::slice::from_ref(&primer),
            &ScanOptions {
                max_mismatches: 0,
                scan_reverse_complement: false,
            },
        )
        .expect("scan without revcomp");
        assert_eq!(without_rc.total_hits, 1);
        assert_eq!(without_rc.hits[0].strand, '+');
        assert_eq!(without_rc.summary[0].reverse_hits, 0);
    }

    #[test]
    fn primer_length_limit_counts_bases_not_formatting_whitespace() {
        assert_eq!(normalize_query_with_limit(" a u g ", 3).unwrap(), "ATG");
        assert!(
            normalize_query_with_limit("a u g c", 3)
                .unwrap_err()
                .to_string()
                .contains("limit of 3")
        );
    }

    #[test]
    fn non_ascii_primer_symbols_cannot_alias_ascii_bases() {
        for sequence in ["Ł", "Ń", "Ŕ", "AŁGC"] {
            assert!(Primer::from_name_and_sequence("p", sequence).is_err());
        }
        assert_eq!(
            Primer::from_name_and_sequence("p", " au gc ")
                .unwrap()
                .sequence,
            "ATGC"
        );
    }

    #[test]
    fn primer_names_reject_blank_and_control_characters() {
        for name in ["", "  ", "p\t1", "p\n1", "p\u{1b}1"] {
            assert!(Primer::from_name_and_sequence(name, "ATGC").is_err());
        }
        assert!(Primer::from_name_and_sequence("p α", "ATGC").is_ok());
    }

    #[test]
    fn public_primer_mutations_are_rejected_before_scanning() {
        let mut primer = Primer::from_name_and_sequence("p", "ATGC").unwrap();
        primer.sequence = "AT".into();
        assert!(scan_sequence("ATG", "chr", &[primer], &ScanOptions::default()).is_err());
        let mut primer = Primer::from_name_and_sequence("p", "ATGC").unwrap();
        primer.reverse_complement = "AAAA".into();
        assert!(scan_sequence("ATGC", "chr", &[primer], &ScanOptions::default()).is_err());
    }

    fn panel_text(text: &str) -> Result<Vec<Primer>> {
        let file = tmp_path("validation-panel.tsv");
        std::fs::write(&file, text)?;
        let result = load_primers(&file);
        std::fs::remove_file(file)?;
        result
    }

    #[test]
    fn duplicate_panel_and_library_names_are_rejected() {
        assert!(panel_text("name\tsequence\np\tATGC\np\tAAAA\n").is_err());
        let primers = vec![
            Primer::from_name_and_sequence("p", "ATGC").unwrap(),
            Primer::from_name_and_sequence("p", "AAAA").unwrap(),
        ];
        assert!(scan_sequence("ATGCAAAA", "chr", &primers, &ScanOptions::default()).is_err());
    }

    #[test]
    fn extra_panel_columns_are_not_silently_ignored() {
        assert!(panel_text("p\tATGC\tmetadata\n").is_err());
        assert!(panel_text("p\tATGC\t\n").is_err());
        assert!(panel_text("p,ATGC,metadata\n").is_err());
        assert_eq!(panel_text("\tATGC\n").unwrap()[0].name, "primer_0001");
        assert_eq!(panel_text("ATGC\n").unwrap()[0].name, "primer_0001");
    }

    #[test]
    fn panel_errors_use_physical_line_numbers() {
        let error = panel_text("# comment\n\nname\tsequence\np\tAXGC\n").unwrap_err();
        assert!(error.to_string().contains("line 4"));
    }

    fn fasta_text(text: &str) -> Result<ScanResult> {
        let file = tmp_path("validation-reference.fa");
        std::fs::write(&file, text)?;
        let primer = Primer::from_name_and_sequence("p", "ATGC")?;
        let result = scan_references(
            std::slice::from_ref(&file),
            &[primer],
            &ScanOptions {
                max_mismatches: 0,
                scan_reverse_complement: false,
            },
        );
        std::fs::remove_file(file)?;
        result
    }

    #[test]
    fn bom_prefixed_primer_and_fasta_files_are_accepted() {
        let primers = panel_text("\u{feff}name\tsequence\np\tATGC\n").unwrap();
        assert_eq!(primers[0].sequence, "ATGC");
        assert_eq!(fasta_text("\u{feff}>chr\nATGC\n").unwrap().total_hits, 1);
    }

    #[test]
    fn bounded_line_read_stops_before_consuming_an_oversized_line() {
        let mut input = std::io::Cursor::new(vec![b'A'; 1_000]);
        let mut line = Vec::new();
        assert_eq!(read_line_bounded(&mut input, &mut line, 8).unwrap(), 9);
        assert_eq!(line.len(), 9);
        assert_eq!(input.position(), 9);
    }

    #[test]
    fn bounded_read_reports_oversize_before_interpreting_partial_utf8() {
        let mut input = std::io::Cursor::new(vec![b'A', 0xc3, 0xa9, b'\n']);
        let mut line = Vec::new();
        assert_eq!(read_line_bounded(&mut input, &mut line, 1).unwrap(), 2);
        assert_eq!(input.position(), 2);
        assert!(std::str::from_utf8(&line).is_err());
    }

    #[test]
    fn contig_identifiers_are_required_and_output_safe() {
        assert!(fasta_text("> \nATGC\n").is_err());
        assert!(parse_contig_name("chr\u{1b}1").is_err());
        assert_eq!(parse_contig_name("chr1 description").unwrap(), "chr1");
        let primer = Primer::from_name_and_sequence("p", "ATGC").unwrap();
        assert!(scan_sequence("ATGC", "chr\t1", &[primer], &ScanOptions::default()).is_err());
    }

    #[test]
    fn duplicate_contig_names_are_not_ambiguous_output_coordinates() {
        let error = fasta_text(">same one\nATGC\n>same two\nATGC\n").unwrap_err();
        assert!(error.to_string().contains("duplicate FASTA contig"));
        assert!(error.to_string().contains("line 3"));
    }

    #[test]
    fn empty_fasta_files_are_distinct_from_named_empty_contigs() {
        assert!(fasta_text("").is_err());
        assert!(fasta_text("\n \n").is_err());
        assert_eq!(fasta_text(">chr1\n").unwrap().total_hits, 0);
    }

    #[test]
    fn reference_unicode_and_controls_are_rejected_without_changing_ascii_ambiguity() {
        let primer = Primer::from_name_and_sequence("p", "ATGC").unwrap();
        let options = ScanOptions {
            max_mismatches: 0,
            scan_reverse_complement: false,
        };
        for text in ["AŁGC", "AT\tGC"] {
            assert!(scan_sequence(text, "chr", std::slice::from_ref(&primer), &options).is_err());
        }
        assert_eq!(
            scan_sequence("AT?C", "chr", &[primer], &options)
                .unwrap()
                .total_hits,
            1
        );
    }

    #[test]
    fn input_directories_are_rejected_before_reading() {
        let directory = tmp_path("input-dir");
        std::fs::create_dir(&directory).unwrap();
        let result = load_primers(&directory);
        std::fs::remove_dir(directory).unwrap();
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("not a regular file")
        );
    }

    #[cfg(unix)]
    #[test]
    fn input_named_pipes_are_rejected_without_blocking() {
        let file = tmp_path("input-pipe");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&file)
                .status()
                .unwrap()
                .success()
        );
        let result = load_primers(&file);
        std::fs::remove_file(file).unwrap();
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("not a regular file")
        );
    }

    #[test]
    fn gzip_content_is_detected_without_a_gz_suffix() {
        let file = tmp_path("compressed-reference.fa");
        let handle = File::create(&file).unwrap();
        let mut encoder = flate2::write::GzEncoder::new(handle, flate2::Compression::default());
        encoder.write_all(b">chr\nATGC\n").unwrap();
        encoder.finish().unwrap();
        let primer = Primer::from_name_and_sequence("p", "ATGC").unwrap();
        let result = scan_references(
            std::slice::from_ref(&file),
            &[primer],
            &ScanOptions {
                max_mismatches: 0,
                scan_reverse_complement: false,
            },
        );
        std::fs::remove_file(file).unwrap();
        assert_eq!(result.unwrap().total_hits, 1);
    }
}
