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

#[test]
fn file_aggregation_preserves_counts_across_contigs_and_references() {
    use primer_scout::{scan_references, scan_references_summary};
    let primer = Primer::from_name_and_sequence("synthetic", "AT").unwrap();
    let options = ScanOptions {
        max_mismatches: 1,
        scan_reverse_complement: true,
    };
    let root = std::env::temp_dir().join(format!("primer_aggregate_{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let paths = [root.join("one.fa"), root.join("two.fa")];
    std::fs::write(&paths[0], ">one\nATATGCA\n>empty\n").unwrap();
    std::fs::write(&paths[1], ">two\nTCATCAT\n").unwrap();
    let detailed = scan_references(&paths, std::slice::from_ref(&primer), &options).unwrap();
    let aggregate = scan_references_summary(&paths, &[primer], &options).unwrap();
    assert_eq!(aggregate.total_hits, detailed.total_hits);
    assert_eq!(
        serde_json::to_value(&aggregate.summary).unwrap(),
        serde_json::to_value(&detailed.summary).unwrap()
    );
    assert!(aggregate.hits.is_empty());
    for path in paths {
        std::fs::remove_file(path).unwrap();
    }
    std::fs::remove_dir(root).unwrap();
}

#[test]
fn in_memory_hit_order_is_independent_of_panel_input_order() {
    let first = Primer::from_name_and_sequence("a", "AT").unwrap();
    let second = Primer::from_name_and_sequence("z", "GC").unwrap();
    let options = ScanOptions::default();
    let left = scan_sequence(
        "ATGCATGC",
        "fixture",
        &[first.clone(), second.clone()],
        &options,
    )
    .unwrap();
    let right = scan_sequence("ATGCATGC", "fixture", &[second, first], &options).unwrap();
    assert_eq!(
        serde_json::to_value(left.hits).unwrap(),
        serde_json::to_value(right.hits).unwrap()
    );
}

#[test]
fn detailed_hit_budget_is_shared_across_primers_and_does_not_limit_aggregation() {
    use primer_scout::{ScanDetail, ScanSettings, scan_sequence_with_settings};
    let primers = [
        Primer::from_name_and_sequence("a", "A").unwrap(),
        Primer::from_name_and_sequence("b", "A").unwrap(),
    ];
    let options = ScanOptions {
        max_mismatches: 0,
        scan_reverse_complement: false,
    };
    let capped = ScanSettings {
        detail: ScanDetail::Hits,
        max_hits: Some(3),
        ..ScanSettings::default()
    };
    let error =
        scan_sequence_with_settings("AA", "fixture", &primers, &options, &capped).unwrap_err();
    assert!(error.to_string().contains("limit of 3"));
    let allowed = ScanSettings {
        max_hits: Some(4),
        ..capped.clone()
    };
    assert_eq!(
        scan_sequence_with_settings("AA", "fixture", &primers, &options, &allowed)
            .unwrap()
            .hits
            .len(),
        4
    );
    let aggregate = ScanSettings {
        detail: ScanDetail::Summary,
        max_hits: Some(0),
        ..ScanSettings::default()
    };
    let result =
        scan_sequence_with_settings("AA", "fixture", &primers, &options, &aggregate).unwrap();
    assert_eq!(result.total_hits, 4);
    assert!(result.hits.is_empty());
}

#[test]
fn hit_budget_covers_all_input_files_not_just_each_contig() {
    use primer_scout::{ScanDetail, ScanSettings, scan_references_with_settings};
    let root = std::env::temp_dir().join(format!("primer_budget_{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let paths = [root.join("one.fa"), root.join("two.fa")];
    for path in &paths {
        std::fs::write(path, ">fixture\nAA\n").unwrap();
    }
    let primer = Primer::from_name_and_sequence("synthetic", "A").unwrap();
    let options = ScanOptions {
        max_mismatches: 0,
        scan_reverse_complement: false,
    };
    let settings = ScanSettings {
        detail: ScanDetail::Hits,
        max_hits: Some(3),
        ..ScanSettings::default()
    };
    let error = scan_references_with_settings(&paths, &[primer], &options, &settings).unwrap_err();
    assert!(error.to_string().contains("limit of 3"));
    for path in paths {
        std::fs::remove_file(path).unwrap();
    }
    std::fs::remove_dir(root).unwrap();
}

#[test]
fn reference_policies_keep_legacy_behavior_and_handling_of_unknown_symbols_explicit() {
    use primer_scout::{ReferencePolicy, ScanSettings, scan_sequence_with_settings};
    let primer = Primer::from_name_and_sequence("synthetic", "ATGC").unwrap();
    let options = ScanOptions {
        max_mismatches: 0,
        scan_reverse_complement: false,
    };
    let strict = ScanSettings {
        reference_policy: ReferencePolicy::Strict,
        ..ScanSettings::default()
    };
    let concrete = ScanSettings {
        reference_policy: ReferencePolicy::Concrete,
        ..ScanSettings::default()
    };
    assert_eq!(
        scan_sequence("AT?C", "fixture", std::slice::from_ref(&primer), &options)
            .unwrap()
            .total_hits,
        1
    );
    let error = scan_sequence_with_settings(
        "AT?C",
        "fixture",
        std::slice::from_ref(&primer),
        &options,
        &strict,
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("offset 2"));
    assert_eq!(
        scan_sequence_with_settings(
            "ATNC",
            "fixture",
            std::slice::from_ref(&primer),
            &options,
            &strict
        )
        .unwrap()
        .total_hits,
        1
    );
    assert_eq!(
        scan_sequence_with_settings(
            "ATNC",
            "fixture",
            std::slice::from_ref(&primer),
            &options,
            &concrete
        )
        .unwrap()
        .total_hits,
        0
    );
    let relaxed = ScanOptions {
        max_mismatches: 1,
        ..options
    };
    assert_eq!(
        scan_sequence_with_settings("ATNC", "fixture", &[primer], &relaxed, &concrete)
            .unwrap()
            .total_hits,
        1
    );
}

#[test]
fn repeated_reference_paths_do_not_silently_double_counts() {
    use primer_scout::scan_references_summary;
    let path = std::path::PathBuf::from("data/demo.fa");
    let alias = std::path::PathBuf::from("data/./demo.fa");
    let primer = Primer::from_name_and_sequence("fixture", "ATGC").unwrap();
    let error =
        scan_references_summary(&[path, alias], &[primer], &ScanOptions::default()).unwrap_err();
    assert!(error.to_string().contains("duplicate reference input"));
}
