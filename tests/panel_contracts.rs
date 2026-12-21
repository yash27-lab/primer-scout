use primer_scout::{Primer, load_primers};

#[test]
fn indented_comments() {
    let p = panel("   # note\nalpha\tATGC\n").unwrap();
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].name, "alpha");
}

#[test]
fn iupac_panel() {
    let p = panel("alpha\tACGTRYSWKMBDHVN\n").unwrap();
    assert_eq!(p[0].sequence, "ACGTRYSWKMBDHVN");
    p[0].validate().unwrap();
}

#[test]
fn lowercase_rna() {
    let p = panel("alpha\taugc\n").unwrap();
    assert_eq!(p[0].sequence, "ATGC");
    p[0].validate().unwrap();
}

#[test]
fn empty_sequence() {
    assert!(panel("alpha\t\n").is_err());
}

#[test]
fn generated_collision() {
    assert!(panel("primer_0002\tATGC\n\tGCTA\n").is_err());
}

#[test]
fn comments_only() {
    let e = panel("# note\n\n").unwrap_err();
    assert!(e.to_string().contains("no primers found"));
}

#[test]
fn header_only() {
    assert!(panel("name\tsequence\n").is_err());
}

#[test]
fn interleaved_comments() {
    let p = panel("ATGC\n# note\n\nGCTA\n").unwrap();
    assert_eq!(p.len(), 2);
    assert_eq!(p[1].name, "primer_0002");
}

#[test]
fn leading_comments() {
    assert_eq!(
        panel("# note\n\nname\tsequence\nalpha\tATGC\n").unwrap()[0].name,
        "alpha"
    );
}

#[test]
fn no_final_newline() {
    assert_eq!(panel("alpha\tATGC").unwrap()[0].sequence, "ATGC");
}

#[test]
fn crlf() {
    let p = panel("name\tsequence\r\nalpha\tATGC\r\n").unwrap();
    assert_eq!(p[0].sequence, "ATGC");
}

#[test]
fn header_case() {
    assert_eq!(panel("NAME\tSEQUENCE\nalpha\tATGC\n").unwrap().len(), 1);
}

#[test]
fn header_aliases() {
    for h in ["name\tsequence", "primer\tseq", "id\tprimer"] {
        let p = panel(&format!("{h}\nalpha\tATGC\n")).unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].name, "alpha");
    }
}

#[test]
fn csv_without_header() {
    let p = panel("alpha,ATGC\nbeta,GCTA\n").unwrap();
    assert_eq!(p.len(), 2);
    assert_eq!(p[1].name, "beta");
}

#[test]
fn sequence_only() {
    let p = panel("ATGC\nGCTA\n").unwrap();
    assert_eq!(p[0].name, "primer_0001");
    assert_eq!(p[1].name, "primer_0002");
}

fn panel(text: &str) -> anyhow::Result<Vec<Primer>> {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let path = std::env::temp_dir().join(format!(
        "primer_panel_contract_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::write(&path, text)?;
    let result = load_primers(&path);
    std::fs::remove_file(path)?;
    result
}

#[test]
fn quoted_csv_preserves_commas_and_escaped_quotes_in_names() {
    let primers =
        panel("name,sequence\n\"alpha, beta\",\"ATGC\"\n\"gamma \"\"quoted\"\"\",GCTA\n").unwrap();
    assert_eq!(primers[0].name, "alpha, beta");
    assert_eq!(primers[1].name, "gamma \"quoted\"");
    assert_eq!(primers[0].sequence, "ATGC");
}

#[test]
fn malformed_quoted_rows_fail_at_the_physical_line() {
    for text in [
        "name,sequence\n\"unterminated,ATGC\n",
        "name,sequence\n\"alpha\"junk,ATGC\n",
    ] {
        let error = panel(text).unwrap_err();
        assert!(error.to_string().contains("line 2"));
    }
}

#[test]
fn unnamed_rows_do_not_lock_the_delimiter_before_named_rows() {
    let panel = panel("ATGC\nalpha\tGCTA\n").unwrap();
    assert_eq!(panel[0].name, "primer_0001");
    assert_eq!(panel[1].name, "alpha");
}

#[test]
fn mixed_named_row_delimiters_are_rejected_with_a_line_number() {
    let error = panel("alpha\tATGC\nbeta,GCTA\n").unwrap_err();
    assert!(
        error
            .to_string()
            .contains("mixed primer delimiters at line 2")
    );
}

#[test]
fn a_sequence_only_header_does_not_consume_a_generated_name() {
    let primers = panel("# generated panel\nSequence\nATGC\nGCTA\n").unwrap();
    assert_eq!(primers.len(), 2);
    assert_eq!(primers[0].name, "primer_0001");
    assert_eq!(primers[1].sequence, "GCTA");
}
