//! Converts an external editor's label-track export into `fixture.json`
//! regions -- the Phase 1 bootstrapping workflow
//! (spec/08-fault-detection.md §8.9): "any interface into any recorder at
//! 48 kHz mono; annotate regions in an external editor's label track;
//! `cargo xtask fixture new <class> <slug>` scaffolds the folder and
//! converts the label export to `fixture.json`."
//!
//! Format: Audacity's label-track export (Tracks > ... > Export Labels) --
//! one region per line, tab-separated `start_seconds\tend_seconds\t[label
//! text]`. The label text (third column, if present) is ignored; the class
//! comes from the `<class>` CLI argument, not the label text. Falls back to
//! whitespace-splitting for editors that export space- rather than
//! tab-delimited columns.

use mictrace_engine::fixture::Region;

pub fn parse(text: &str) -> anyhow::Result<Vec<Region>> {
    let mut regions = Vec::new();

    for (i, raw_line) in text.lines().enumerate() {
        let lineno = i + 1;
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        let mut fields: Vec<&str> = line
            .split('\t')
            .map(str::trim)
            .filter(|f| !f.is_empty())
            .collect();
        if fields.len() < 2 {
            fields = line.split_whitespace().collect();
        }
        if fields.len() < 2 {
            anyhow::bail!(
                "label track line {lineno}: expected \"start<TAB>end[<TAB>label]\", got {raw_line:?}"
            );
        }

        let start_s: f64 = fields[0].parse().map_err(|_| {
            anyhow::anyhow!("label track line {lineno}: bad start time {:?}", fields[0])
        })?;
        let end_s: f64 = fields[1].parse().map_err(|_| {
            anyhow::anyhow!("label track line {lineno}: bad end time {:?}", fields[1])
        })?;
        if end_s <= start_s {
            anyhow::bail!(
                "label track line {lineno}: end ({end_s}) must be greater than start ({start_s})"
            );
        }

        regions.push(Region { start_s, end_s });
    }

    Ok(regions)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tab_separated_audacity_export() {
        let text = "4.2\t4.95\tclick\n12.1\t13.4\tclick\n";
        let regions = parse(text).expect("valid label track");
        assert_eq!(
            regions,
            vec![
                Region {
                    start_s: 4.2,
                    end_s: 4.95
                },
                Region {
                    start_s: 12.1,
                    end_s: 13.4
                },
            ]
        );
    }

    #[test]
    fn parses_two_column_export_with_no_label_text() {
        let regions = parse("1.0\t2.0\n").expect("valid label track");
        assert_eq!(
            regions,
            vec![Region {
                start_s: 1.0,
                end_s: 2.0
            }]
        );
    }

    #[test]
    fn falls_back_to_whitespace_splitting() {
        let regions = parse("1.0 2.0 click\n").expect("valid label track");
        assert_eq!(
            regions,
            vec![Region {
                start_s: 1.0,
                end_s: 2.0
            }]
        );
    }

    #[test]
    fn skips_blank_lines() {
        let regions = parse("1.0\t2.0\n\n   \n3.0\t4.0\n").expect("valid label track");
        assert_eq!(regions.len(), 2);
    }

    #[test]
    fn rejects_end_before_or_equal_start() {
        let err = parse("5.0\t5.0\n").unwrap_err();
        assert!(err.to_string().contains("must be greater than"));
    }

    #[test]
    fn rejects_non_numeric_fields() {
        let err = parse("start\tend\n").unwrap_err();
        assert!(err.to_string().contains("bad start time"));
    }

    #[test]
    fn rejects_a_single_column_line() {
        let err = parse("4.2\n").unwrap_err();
        assert!(err.to_string().contains("expected"));
    }
}
