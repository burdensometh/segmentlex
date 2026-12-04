use std::env;
use std::path::PathBuf;
use std::time::Duration;

use segmentlex::cursor::CursorConfig;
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
    let args: Vec<String> = env::args().skip(1).collect();
    let mut iter = args.into_iter();
    let command = iter.next().unwrap_or_else(|| "help".into());
    match command.as_str() {
        "demo" => demo(
            iter.next()
                .map(PathBuf::from)
                .unwrap_or_else(|| env::temp_dir().join("segmentlex-demo")),
        ),
        "query" => {
            let root = iter.next().ok_or("query requires INDEX")?;
            let text = iter.collect::<Vec<_>>().join(" ");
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
            let root = iter.next().ok_or("merge requires INDEX")?;
            let catalog = Catalog::open(root)?;
            let merger = Merger::new(catalog);
            match merger.plan_all() {
                Some(plan) => println!("{:?}", merger.execute(plan)?),
                None => println!("nothing to merge"),
            }
            Ok(())
        }
        "cursor" => cursor_command(iter.collect()),
        _ => {
            println!(
                "usage: segmentlex demo [INDEX] | query INDEX QUERY | merge INDEX |\n\
                 \x20      cursor create INDEX QUERY [--page-size N] [--ttl-ms MS] |\n\
                 \x20      cursor next INDEX TOKEN QUERY |\n\
                 \x20      cursor close INDEX TOKEN"
            );
            Ok(())
        }
    }
}

/// Machine-friendly cursor protocol used by the restart test and by shell
/// workflows. Every continuation prints the next `TOKEN` as its last line.
fn cursor_command(args: Vec<String>) -> Result<(), Box<dyn std::error::Error>> {
    let mut iter = args.into_iter();
    let sub = iter.next().ok_or("cursor requires create|next|close")?;
    match sub.as_str() {
        "create" => {
            let root = iter.next().ok_or("cursor create requires INDEX")?;
            let mut page_size = 10usize;
            let mut ttl_ms = 30 * 60 * 1000u64;
            let mut query_parts = Vec::new();
            while let Some(arg) = iter.next() {
                match arg.as_str() {
                    "--page-size" => {
                        page_size = iter.next().ok_or("--page-size requires a value")?.parse()?;
                    }
                    value if value.starts_with("--page-size=") => {
                        page_size = value.trim_start_matches("--page-size=").parse()?;
                    }
                    "--ttl-ms" => {
                        ttl_ms = iter.next().ok_or("--ttl-ms requires a value")?.parse()?;
                    }
                    value if value.starts_with("--ttl-ms=") => {
                        ttl_ms = value.trim_start_matches("--ttl-ms=").parse()?;
                    }
                    other => query_parts.push(other.to_owned()),
                }
            }
            let query = query_parts.join(" ");
            if query.is_empty() {
                return Err("cursor create requires QUERY".into());
            }
            let catalog = Catalog::open(root)?;
            let expr = QueryParser::default().parse(&query)?;
            let config = CursorConfig::new(page_size, Duration::from_millis(ttl_ms))?;
            let cursor = catalog.create_search_cursor(&expr, &SearchOptions::default(), config)?;
            println!("GENERATION\t{}", cursor.generation());
            println!("TOKEN\t{}", cursor.token());
            Ok(())
        }
        "next" => {
            let root = iter.next().ok_or("cursor next requires INDEX")?;
            let token = iter.next().ok_or("cursor next requires TOKEN")?;
            let query = iter.collect::<Vec<_>>().join(" ");
            if query.is_empty() {
                return Err("cursor next requires QUERY (must match create)".into());
            }
            let catalog = Catalog::open(root)?;
            let expr = QueryParser::default().parse(&query)?;
            let page = catalog.advance_cursor(&token, &expr, &SearchOptions::default())?;
            println!(
                "PAGE\t{}\t{}\t{}",
                page.page_number,
                page.delivered,
                if page.has_more { 1 } else { 0 }
            );
            for hit in &page.hits {
                println!("HIT\t{}\t{:.12}", hit.key, hit.score);
            }
            println!("TOKEN\t{}", page.token);
            Ok(())
        }
        "close" => {
            let root = iter.next().ok_or("cursor close requires INDEX")?;
            let token = iter.next().ok_or("cursor close requires TOKEN")?;
            let catalog = Catalog::open(root)?;
            catalog.close_cursor(&token)?;
            println!("CLOSED\tok");
            Ok(())
        }
        other => Err(format!("unknown cursor subcommand {other:?}").into()),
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
