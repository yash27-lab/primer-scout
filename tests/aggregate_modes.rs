use primer_scout::{Primer, ScanOptions, scan_sequence, scan_sequence_summary};

#[test]
fn summary_only_never_retains_dense_hit_rows() {
    let primer = Primer::from_name_and_sequence("synthetic", "A").unwrap();
    let options = ScanOptions {
        max_mismatches: 0,
        scan_reverse_complement: false,
    };
    let dense = "A".repeat(40_000);
    let summary = scan_sequence_summary(&dense, "fixture", &[primer], &options).unwrap();
    assert_eq!(summary.total_hits, 40_000);
    assert_eq!(summary.summary[0].perfect_hits, 40_000);
    assert!(summary.hits.is_empty());
}

#[test]
fn sequence_aggregation_matches_detailed_results() {
    let primers = [
        Primer::from_name_and_sequence("b", "TGYA").unwrap(),
        Primer::from_name_and_sequence("a", "ATGC").unwrap(),
    ];
    let options = ScanOptions {
        max_mismatches: 1,
        scan_reverse_complement: true,
    };
    let detailed = scan_sequence("ATGCTGCATGTA", "fixture", &primers, &options).unwrap();
    let aggregate = scan_sequence_summary("ATGCTGCATGTA", "fixture", &primers, &options).unwrap();
    assert_eq!(aggregate.total_hits, detailed.total_hits);
    assert_eq!(
        serde_json::to_value(&aggregate.summary).unwrap(),
        serde_json::to_value(&detailed.summary).unwrap()
    );
    assert!(aggregate.hits.is_empty());
}
