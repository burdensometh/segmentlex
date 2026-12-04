use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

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
        "upsert" => {
            let root = args.next().ok_or("upsert requires INDEX")?;
            let tsv = args
                .next()
                .ok_or("upsert requires TSV file (key\\tfield\\ttext)")?;
            let documents = read_tsv_documents(Path::new(&tsv))?;
            let catalog = Catalog::open(root)?;
            let batch = DocumentBatch::from_documents(documents);
            let generation = IndexWriter::new(catalog).upsert(batch)?;
            println!("upserted\tgeneration={generation}");
            Ok(())
        }
        "stats" => {
            let root = args.next().ok_or("stats requires INDEX")?;
            let catalog = Catalog::open(root)?;
            let snapshot = catalog.snapshot();
            println!(
                "generation={}\tsegments={}\tlive_documents={}",
                snapshot.generation(),
                snapshot.segment_count(),
                snapshot.live_documents().count()
            );
            for ((field, term), stat) in snapshot.term_stats() {
                println!(
                    "term\t{field}\t{term}\ttf={}\tdf={}",
                    stat.total_frequency, stat.document_frequency
                );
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
            println!(
                "usage: segmentlex demo [INDEX] | query INDEX QUERY | upsert INDEX TSV | stats INDEX | merge INDEX"
            );
            Ok(())
        }
    }
}

/// Reads `key\tfield\ttext` rows (one document may span several rows with the
/// same key). Keys are grouped in first-seen order; a file may mix keys that
/// are new and keys that already exist, which becomes one atomic upsert batch.
fn read_tsv_documents(path: &Path) -> Result<Vec<Document>, Box<dyn std::error::Error>> {
    let body = fs::read_to_string(path)?;
    let mut order: Vec<String> = Vec::new();
    let mut fields: BTreeMap<String, Vec<Field>> = BTreeMap::new();
    for (line_index, line) in body.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.splitn(3, '\t').collect();
        if parts.len() != 3 {
            return Err(format!(
                "{}:{}: expected key<TAB>field<TAB>text",
                path.display(),
                line_index + 1
            )
            .into());
        }
        let (key, field_name, text) = (parts[0], parts[1], parts[2]);
        if key.trim().is_empty() || field_name.trim().is_empty() {
            return Err(format!(
                "{}:{}: empty key or field name",
                path.display(),
                line_index + 1
            )
            .into());
        }
        if !fields.contains_key(key) {
            order.push(key.to_owned());
            fields.insert(key.to_owned(), Vec::new());
        }
        fields
            .get_mut(key)
            .expect("key inserted above")
            .push(Field::new(field_name, text));
    }
    if order.is_empty() {
        return Err("TSV contains no document rows".into());
    }
    Ok(order
        .into_iter()
        .map(|key| {
            let fields = fields.remove(&key).unwrap_or_default();
            Document::new(key, fields)
        })
        .collect())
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
    if let Some(plan) = merger.plan_all() {
        println!("merge={:?}", merger.execute(plan)?)
    }
    println!(
        "generation={} after={:?}",
        catalog.generation(),
        catalog.snapshot().search(&expr, &SearchOptions::default())
    );
    Ok(())
}
