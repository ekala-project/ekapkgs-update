//! `categorize-failures`: (re)classify recorded failures, optionally with
//! the LLM fallback, and print the distribution.

use std::collections::BTreeMap;

use anyhow::Context;
use tracing::warn;

use crate::config::LlmConfig;
use crate::database::{Database, LogToClassify};
use crate::failure_category::{self, CategorySource, Classification, FailureCategory};
use crate::llm::LlmClient;

/// Rows read per query.
const CHUNK: i64 = 200;

pub struct CategorizeOptions {
    pub database: String,
    /// Repo label (`default` = `''`).
    pub repo: Option<String>,
    pub recompute: bool,
    /// LLM settings when `--llm` was given.
    pub llm: Option<LlmConfig>,
    pub dry_run: bool,
    pub stats: bool,
}

pub async fn categorize_failures(options: CategorizeOptions) -> anyhow::Result<()> {
    let path = shellexpand::tilde(&options.database).to_string();
    let db = Database::new(&path).await?;
    let repo = options
        .repo
        .as_deref()
        .map(crate::commands::run::preservation::repo_from_label);
    let llm = options
        .llm
        .as_ref()
        .map(|config| LlmClient::from_config(config).map(|c| c.with_temperature(0.0)))
        .transpose()
        .context("--llm needs an LLM server")?;

    let mut after = 0;
    let mut tally: BTreeMap<(&'static str, &'static str), usize> = BTreeMap::new();
    let (mut classified, mut asked, mut accepted) = (0usize, 0usize, 0usize);
    loop {
        let rows = db
            .logs_to_classify(repo, options.recompute || llm.is_some(), after, CHUNK)
            .await?;
        let Some(last) = rows.last() else { break };
        after = last.id;
        for row in &rows {
            let mut c = if options.recompute {
                failure_category::classify(&row.input())
            } else {
                row.classify()
            };
            let already_llm = c.source == CategorySource::Llm;
            if let (Some(llm), false) = (&llm, already_llm) {
                if failure_category::wants_llm(&c) {
                    asked += 1;
                    if let Some(better) = ask_llm(llm, row, &c).await {
                        accepted += 1;
                        c = better;
                    }
                }
            }
            classified += 1;
            *tally
                .entry((c.category.as_str(), c.source.as_str()))
                .or_default() += 1;
            if options.dry_run {
                println!(
                    "{}\t{}\t{}\t{}\t{}{}",
                    crate::commands::run::preservation::repo_label(&row.repo_name),
                    row.attr_path,
                    c.category,
                    c.source.as_str(),
                    c.detail.as_deref().unwrap_or("-"),
                    if c.dependency_failed {
                        " (dependency)"
                    } else {
                        ""
                    }
                );
            } else {
                db.store_failure_category(row.id, &c).await?;
            }
        }
    }
    if !options.dry_run && classified > 0 {
        db.refresh_last_failure_categories().await?;
    }

    println!("Classified {classified} failure log(s).");
    if llm.is_some() {
        println!("LLM: asked about {asked}, accepted {accepted}.");
    }
    if options.stats {
        if options.dry_run {
            print_tally(&tally);
        } else {
            print_stored_stats(&db, repo).await?;
        }
    }
    Ok(())
}

/// Ask the LLM about one row; `None` when it fails or its answer does not
/// validate (the deterministic result `c` is kept).
async fn ask_llm(
    llm: &LlmClient,
    row: &LogToClassify,
    c: &Classification,
) -> Option<Classification> {
    let window = failure_category::llm_window(&row.error_log);
    if window.trim().is_empty() {
        return None;
    }
    let messages = failure_category::llm_messages(&row.attr_path, &window);
    let response = match llm.chat_completion(messages).await {
        Ok(response) => response,
        Err(e) => {
            warn!("{}: LLM request failed: {e:#}", row.attr_path);
            return None;
        },
    };
    let (category, evidence) = failure_category::validate_llm_answer(response.content()?, &window)?;
    Some(Classification {
        category,
        detail: Some(evidence),
        source: CategorySource::Llm,
        ..c.clone()
    })
}

fn print_tally(tally: &BTreeMap<(&'static str, &'static str), usize>) {
    let total: usize = tally.values().sum();
    let mut by_category: BTreeMap<&str, usize> = BTreeMap::new();
    for ((category, _), n) in tally {
        *by_category.entry(category).or_default() += n;
    }
    let mut rows: Vec<_> = by_category.into_iter().collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    println!("\n{:<20} {:>6} {:>6}  sources", "category", "rows", "%");
    for (category, n) in rows {
        let sources: Vec<String> = tally
            .iter()
            .filter(|((c, _), _)| *c == category)
            .map(|((_, s), k)| format!("{s} {k}"))
            .collect();
        println!(
            "{category:<20} {n:>6} {:>5.1}%  {}",
            percent(n, total),
            sources.join(", ")
        );
    }
}

async fn print_stored_stats(db: &Database, repo: Option<&str>) -> anyhow::Result<()> {
    let counts = db.failure_category_counts(repo).await?;
    let mut tally: BTreeMap<(&'static str, &'static str), usize> = BTreeMap::new();
    let mut dependency = 0;
    for row in &counts {
        let category = row
            .category
            .as_deref()
            .and_then(FailureCategory::parse)
            .map_or("(none)", FailureCategory::as_str);
        let source = row
            .source
            .as_deref()
            .and_then(CategorySource::parse)
            .map_or("(none)", CategorySource::as_str);
        let n = usize::try_from(row.count).unwrap_or(0);
        *tally.entry((category, source)).or_default() += n;
        if row.dependency {
            dependency += n;
        }
    }
    print_tally(&tally);
    let total: usize = tally.values().sum();
    println!(
        "\nfailing derivation is a dependency: {dependency} ({:.1}%)",
        percent(dependency, total)
    );
    Ok(())
}

#[allow(clippy::cast_precision_loss)]
fn percent(n: usize, total: usize) -> f64 {
    if total == 0 {
        0.0
    } else {
        n as f64 * 100.0 / total as f64
    }
}
