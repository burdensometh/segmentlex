use std::env;
use std::path::PathBuf;

use segmentlex::analysis::Analyzer;
use segmentlex::analysis::synonym::SynonymGraph;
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
            match merger.plan_all() {
                Some(plan) => println!("{:?}", merger.execute(plan)?),
                None => println!("nothing to merge"),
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

    // Versioned synonym graph: word <-> multi-word phrase, symmetric.
    let graph = SynonymGraph::builder(1)
        .add_rule(&Analyzer::v2(), &["dog"], &["domestic", "canine"])?
        .build()?;
    catalog.register_synonyms(graph)?;
    catalog.set_synonym_version(1)?;

    let mut second = DocumentBatch::new();
    second.push(Document::new(
        "doc-c",
        vec![
            Field::new("title", "Segment merge"),
            Field::new("body", "merge keeps phrase score and highlight stable"),
        ],
    ));
    second.push(Document::new(
        "doc-d",
        vec![
            Field::new("title", "Pet notes"),
            Field::new("body", "the domestic canine naps after lunch"),
        ],
    ));
    writer.commit(second)?;

    let mut options = SearchOptions::default();
    options.synonyms = catalog.synonym_registry();
    let phrase = QueryParser::default().parse("body:\"term positions\" OR title:merge")?;
    let synonym = QueryParser::default().parse("body:dog")?;
    println!(
        "generation={} phrase={:?}",
        catalog.generation(),
        catalog.snapshot().search(&phrase, &options)
    );
    println!(
        "synonym dog (expands to \"domestic canine\")={:?}",
        catalog.snapshot().search(&synonym, &options)
    );
    let merger = Merger::new(catalog.clone());
    if let Some(plan) = merger.plan_all() {
        println!("merge={:?}", merger.execute(plan)?)
    }
    println!(
        "generation={} after_merge={:?}",
        catalog.generation(),
        catalog.snapshot().search(&synonym, &options)
    );
    Ok(())
}
