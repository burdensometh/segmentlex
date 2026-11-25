use segmentlex::analysis::Analyzer;
use segmentlex::model::{Document, Field};
use segmentlex::postings::Segment;
use segmentlex::postings::codec::write_segment;
use std::path::PathBuf;

fn main() {
    let path = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .expect("output path");
    let mut segment = Segment::build(
        7,
        vec![
            Document::new(
                "legacy-a",
                vec![
                    Field::new("title", "Old segment"),
                    Field::new("body", "quick brown fox"),
                ],
            ),
            Document::new(
                "legacy-b",
                vec![
                    Field::new("title", "Phrase sample"),
                    Field::new("body", "quick red fox"),
                ],
            ),
        ],
        &Analyzer::v1(),
    )
    .unwrap();
    segment.format_version = 1;
    write_segment(&path, &segment).unwrap();
}
