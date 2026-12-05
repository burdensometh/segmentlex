use std::env;
use std::path::PathBuf;

use segmentlex::merge::Merger;
use segmentlex::{
    Catalog, Document, DocumentBatch, Field, IndexWriter, QueryParser, SearchOptions,
};

fn main() {
    if let Err(error) = run() {
        eprintln!("segmentlex: {error}");
        std::process::exit(2);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args().skip(1);
    let command = args.next().unwrap_or_else(|| "help".into());
    match command.as_str() {
        "demo" => demo(
            args.next()
                .map(PathBuf::from)
                .unwrap_or_else(|| env::temp_dir().join("segmentlex-demo")),
        ),
        "query" => {
            let root = args.next().ok_or("query requires INDEX")?;
            let text = args.collect::<Vec<_>>().join(" ");
            if text.is_empty() {
                return Err("query requires QUERY".into());
            }
            let catalog = Catalog::open(root)?;
            let expr = QueryParser::default().parse(&text)?;
            for hit in catalog.snapshot().search(&expr, &SearchOptions::default()) {
                println!("{:.6}\t{}\t{:?}", hit.score, hit.key, hit.highlights);
            }
            Ok(())
        }
        "merge" => {
            let root = args.next().ok_or("merge requires INDEX")?;
            let catalog = Catalog::open(root)?;
            let merger = Merger::new(catalog);
            let receipts = merger.compact()?;
            if receipts.is_empty() {
                println!("nothing to merge");
            } else {
                for receipt in receipts {
                    println!("{receipt:?}");
                }
            }
            Ok(())
        }
        _ => {
            println!("usage: segmentlex demo [INDEX] | query INDEX QUERY | merge INDEX");
            Ok(())
        }
    }
}

fn demo(root: PathBuf) -> Result<(), Box<dyn std::error::Error>> {
    if root.exists() {
        return Err(format!("demo index already exists: {}", root.display()).into());
    }
    let catalog = Catalog::create(&root)?;
    let writer = IndexWriter::new(catalog.clone());
    let mut first = DocumentBatch::new();
    first.push(Document::new(
        "doc-a",
        vec![
            Field::new("title", "Rust search engine"),
            Field::new("body", "an immutable segment stores term positions"),
        ],
    ));
    first.push(Document::new(
        "doc-b",
        vec![
            Field::new("title", "Phrase queries"),
            Field::new("body", "term positions preserve exact phrase queries"),
        ],
    ));
    writer.commit(first)?;
    let mut second = DocumentBatch::new();
    second.push(Document::new(
        "doc-c",
        vec![
            Field::new("title", "Segment merge"),
            Field::new("body", "merge keeps phrase score and highlight stable"),
        ],
    ));
    writer.commit(second)?;
    let expr = QueryParser::default().parse("body:\"term positions\" OR title:merge")?;
    println!(
        "generation={} before={:?}",
        catalog.generation(),
        catalog.snapshot().search(&expr, &SearchOptions::default())
    );
    let merger = Merger::new(catalog.clone());
    let receipts = merger.compact()?;
    println!("merge={receipts:?}");
    println!(
        "generation={} after={:?}",
        catalog.generation(),
        catalog.snapshot().search(&expr, &SearchOptions::default())
    );
    Ok(())
}
