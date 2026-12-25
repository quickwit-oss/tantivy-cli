use clap::ArgMatches;
use std::convert::From;
use std::io::{self, ErrorKind, Write};
use std::path::Path;
use std::path::PathBuf;
use std::process;
use tantivy::aggregation::agg_req::Aggregations;
use tantivy::aggregation::AggContextParams;
use tantivy::aggregation::AggregationCollector;
use tantivy::collector::TopDocs;
use tantivy::query::{EnableScoring, QueryParser};
use tantivy::schema::Field;
use tantivy::schema::FieldType;
use tantivy::schema::Schema;
use tantivy::Document;
use tantivy::{self, TantivyDocument};
use tantivy::{Index, TERMINATED};

pub fn run_search_cli(matches: &ArgMatches) -> Result<(), String> {
    let index_directory = PathBuf::from(matches.get_one::<String>("index").unwrap());
    let query = matches.get_one::<String>("query").unwrap();
    let agg = matches.get_one::<String>("aggregation");
    let num_hits = matches.get_one::<usize>("num_hits").copied();
    let mut stdout = io::BufWriter::new(io::stdout());
    run_search(&index_directory, query, &agg, num_hits, &mut stdout).map_err(|e| format!("{:?}", e))
}

fn write_doc(output: &mut dyn Write, schema: &Schema, doc: &TantivyDocument) {
    let named_doc = doc.to_named_doc(schema);
    if let Err(e) = writeln!(output, "{}", serde_json::to_string(&named_doc).unwrap()) {
        if e.kind() != ErrorKind::BrokenPipe {
            eprintln!("{}", e);
            process::exit(1)
        }
    }
}

fn run_search(
    directory: &Path,
    query: &str,
    agg: &std::option::Option<&String>,
    num_hits: Option<usize>,
    output: &mut dyn Write,
) -> tantivy::Result<()> {
    let index = Index::open_in_dir(directory)?;
    let schema = index.schema();
    let default_fields: Vec<Field> = schema
        .fields()
        .filter(|(_, field_entry)| match *field_entry.field_type() {
            FieldType::Str(ref text_field_options) => {
                text_field_options.get_indexing_options().is_some()
            }
            _ => false,
        })
        .map(|(field, _)| field)
        .collect();
    let query_parser = QueryParser::new(schema.clone(), default_fields, index.tokenizers().clone());
    let query = query_parser.parse_query(query)?;
    let searcher = index.reader()?.searcher();
    let weight = query.weight(EnableScoring::enabled_from_searcher(&searcher))?;

    if let Some(agg) = agg {
        let agg_req: Aggregations = serde_json::from_str(agg).unwrap();
        let collector = AggregationCollector::from_aggs(agg_req, AggContextParams::default());
        let agg_res = searcher.search(&query, &collector).unwrap();

        if let Err(e) = writeln!(
            output,
            "{}",
            serde_json::to_string_pretty(&agg_res).unwrap()
        ) {
            if e.kind() != ErrorKind::BrokenPipe {
                eprintln!("{}", e);
                process::exit(1)
            }
        }
    } else if let Some(num_hits) = num_hits {
        let top_docs = searcher.search(&query, &TopDocs::with_limit(num_hits).order_by_score())?;
        for (_score, doc_address) in top_docs {
            let doc: TantivyDocument = searcher.doc(doc_address)?;
            write_doc(output, &schema, &doc);
        }
    } else {
        for segment_reader in searcher.segment_readers() {
            let mut scorer = weight.scorer(segment_reader, 1.0)?;
            let store_reader = segment_reader.get_store_reader(100)?;
            while scorer.doc() != TERMINATED {
                let doc_id = scorer.doc();
                let doc: TantivyDocument = store_reader.get(doc_id)?;
                write_doc(output, &schema, &doc);
                scorer.advance();
            }
        }
    }
    output.flush()?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tantivy::schema::{Schema, STORED, TEXT};
    use tantivy::{doc, Index, IndexWriter};

    use super::*;

    struct TestIndex(PathBuf);

    impl TestIndex {
        fn new() -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let directory = std::env::temp_dir().join(format!(
                "tantivy-cli-search-test-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::SeqCst),
            ));
            let _ = fs::remove_dir_all(&directory);
            fs::create_dir_all(&directory).unwrap();

            let mut schema_builder = Schema::builder();
            let title = schema_builder.add_text_field("title", TEXT | STORED);
            let index = Index::create_in_dir(&directory, schema_builder.build()).unwrap();
            let mut writer: IndexWriter = index.writer_with_num_threads(1, 20_000_000).unwrap();
            writer.add_document(doc!(title => "obama obama")).unwrap();
            writer.add_document(doc!(title => "obama")).unwrap();
            writer
                .add_document(doc!(title => "michelle obama"))
                .unwrap();
            writer
                .add_document(doc!(title => "obama president of the united states"))
                .unwrap();
            writer
                .add_document(doc!(title => "unrelated document"))
                .unwrap();
            writer.commit().unwrap();

            TestIndex(directory)
        }

        fn search(&self, query: &str, num_hits: Option<usize>) -> Vec<serde_json::Value> {
            let mut output = Vec::new();
            run_search(&self.0, query, &None, num_hits, &mut output).unwrap();
            String::from_utf8(output)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }
    }

    impl Drop for TestIndex {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn search_without_num_hits_prints_every_matching_document() {
        let index = TestIndex::new();
        let hits = index.search("obama", None);
        assert_eq!(hits.len(), 4);
    }

    #[test]
    fn search_with_num_hits_prints_only_the_best_documents() {
        let index = TestIndex::new();
        let hits = index.search("obama", Some(2));
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0]["title"], serde_json::json!(["obama obama"]));
        assert_eq!(hits[1]["title"], serde_json::json!(["obama"]));
    }

    #[test]
    fn search_with_num_hits_larger_than_the_result_set_prints_all_matches() {
        let index = TestIndex::new();
        let hits = index.search("obama", Some(10));
        assert_eq!(hits.len(), 4);
    }

    #[test]
    fn search_with_num_hits_and_no_match_prints_nothing() {
        let index = TestIndex::new();
        assert!(index.search("nonexistent", Some(2)).is_empty());
    }
}
