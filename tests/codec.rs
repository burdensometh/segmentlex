mod common;
use segmentlex::analysis::Analyzer;
use segmentlex::postings::Segment;
use segmentlex::postings::codec::{read_segment, write_segment};

#[test]
fn v1_absolute_positions_are_read_by_current_codec() {
    let temp = common::TempIndex::new("v1");
    std::fs::create_dir_all(&temp.path).unwrap();
    let path = temp.path.join("legacy.slx");
    let mut original = Segment::build(
        9,
        vec![common::doc("old", "Old format", "quick brown quick fox")],
        &Analyzer::v1(),
    )
    .unwrap();
    original.format_version = 1;
    write_segment(&path, &original).unwrap();
    let loaded = read_segment(&path).unwrap();
    assert_eq!(loaded, original);
    assert_eq!(loaded.format_version, 1);
}

#[test]
fn v2_delta_positions_round_trip() {
    let temp = common::TempIndex::new("v2");
    std::fs::create_dir_all(&temp.path).unwrap();
    let path = temp.path.join("current.slx");
    let original = Segment::build(
        10,
        vec![common::doc("new", "New format", "a a a a b")],
        &Analyzer::v2(),
    )
    .unwrap();
    write_segment(&path, &original).unwrap();
    assert_eq!(read_segment(&path).unwrap(), original);
}

#[test]
fn corrupt_magic_is_rejected() {
    let temp = common::TempIndex::new("bad");
    std::fs::create_dir_all(&temp.path).unwrap();
    let path = temp.path.join("bad.slx");
    std::fs::write(&path, b"not-a-segment").unwrap();
    assert!(read_segment(&path).is_err());
}
