use ops_core::db::Database;
use ops_core::security::clamp_rag_limit;
use regex::Regex;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::LazyLock;

static WORD_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[a-zA-Z0-9]+").unwrap());
static HEADING_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(#{1,6})\s+(.+)$").unwrap());

// ---------------------------------------------------------------------------
// CJK Bigram Tokenizer
// ---------------------------------------------------------------------------

fn is_cjk(ch: char) -> bool {
    matches!(ch, '\u{4E00}'..='\u{9FFF}' | '\u{3400}'..='\u{4DBF}' | '\u{3000}'..='\u{303F}' | '\u{3040}'..='\u{309F}' | '\u{30A0}'..='\u{30FF}' | '\u{AC00}'..='\u{D7AF}')
}

fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;

    // Extract latin/digit words first
    for mat in WORD_RE.find_iter(text) {
        tokens.push(mat.as_str().to_lowercase());
    }

    // CJK bigrams
    while i < chars.len() {
        if is_cjk(chars[i]) {
            if i + 1 < chars.len() && is_cjk(chars[i + 1]) {
                tokens.push(format!("{}{}", chars[i], chars[i + 1]));
            }
            tokens.push(chars[i].to_string());
        }
        i += 1;
    }

    tokens
}

// ---------------------------------------------------------------------------
// Markdown-aware Chunking
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentChunk {
    pub id: String,
    pub collection_id: String,
    pub content: String,
    pub heading: String,
    pub heading_level: u8,
    pub position: i64,
}

/// 将超长文本按 UTF-8 字符边界安全切分，避免单行过长导致单个分块无限膨胀。
fn flush_oversized_content(
    chunks: &mut Vec<DocumentChunk>,
    collection_id: &str,
    heading: &str,
    heading_level: u8,
    position: &mut i64,
    content: &mut String,
    chunk_size: usize,
) {
    while content.len() >= chunk_size {
        let mut split_at = chunk_size;
        while split_at > 0 && !content.is_char_boundary(split_at) {
            split_at -= 1;
        }
        if split_at == 0 {
            split_at = content
                .chars()
                .next()
                .map(char::len_utf8)
                .unwrap_or(content.len());
        }
        let head = content[..split_at].trim().to_string();
        if !head.is_empty() {
            chunks.push(DocumentChunk {
                id: uuid::Uuid::new_v4().to_string(),
                collection_id: collection_id.to_string(),
                content: head,
                heading: heading.to_string(),
                heading_level,
                position: *position,
            });
            *position += 1;
        }
        content.drain(..split_at);
    }
}

fn chunk_markdown(text: &str, collection_id: &str) -> Vec<DocumentChunk> {
    let mut chunks = Vec::new();
    let mut current_heading = String::new();
    let mut current_level: u8 = 0;
    let mut current_content = String::new();
    let mut position = 0;

    let chunk_size = 800;

    let mut in_fence: Option<(char, usize)> = None;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if let Some((fence_ch, fence_len)) = in_fence {
            current_content.push_str(line);
            current_content.push('\n');
            let close_len = trimmed.bytes().take_while(|&b| b == fence_ch as u8).count();
            if close_len >= fence_len && trimmed[close_len..].trim().is_empty() {
                in_fence = None;
            }
            if current_content.len() >= chunk_size {
                flush_oversized_content(
                    &mut chunks,
                    collection_id,
                    &current_heading,
                    current_level,
                    &mut position,
                    &mut current_content,
                    chunk_size,
                );
            }
            continue;
        }
        let open_ch = if trimmed.starts_with("```") {
            Some('`')
        } else if trimmed.starts_with("~~~") {
            Some('~')
        } else {
            None
        };
        if let Some(fence_ch) = open_ch {
            let fence_len = trimmed.bytes().take_while(|&b| b == fence_ch as u8).count();
            if fence_len >= 3 && (fence_ch != '`' || !trimmed[fence_len..].contains('`')) {
                in_fence = Some((fence_ch, fence_len));
                current_content.push_str(line);
                current_content.push('\n');
                if current_content.len() >= chunk_size {
                    flush_oversized_content(
                        &mut chunks,
                        collection_id,
                        &current_heading,
                        current_level,
                        &mut position,
                        &mut current_content,
                        chunk_size,
                    );
                }
                continue;
            }
        }
        if let Some(caps) = HEADING_RE.captures(line) {
            // 遇到新标题时总是先冲刷前一段内容，避免短小节被错误归属到新标题下
            if !current_content.trim().is_empty() {
                chunks.push(DocumentChunk {
                    id: uuid::Uuid::new_v4().to_string(),
                    collection_id: collection_id.to_string(),
                    content: current_content.trim().to_string(),
                    heading: current_heading.clone(),
                    heading_level: current_level,
                    position,
                });
                position += 1;
                current_content.clear();
            }

            current_level = caps[1].len() as u8;
            current_heading = caps[2].trim().to_string();
            current_content.push_str(line);
            current_content.push('\n');
            if current_content.len() >= chunk_size {
                flush_oversized_content(
                    &mut chunks,
                    collection_id,
                    &current_heading,
                    current_level,
                    &mut position,
                    &mut current_content,
                    chunk_size,
                );
            }
        } else {
            current_content.push_str(line);
            current_content.push('\n');

            if current_content.len() >= chunk_size {
                flush_oversized_content(
                    &mut chunks,
                    collection_id,
                    &current_heading,
                    current_level,
                    &mut position,
                    &mut current_content,
                    chunk_size,
                );
            }
        }
    }

    if !current_content.trim().is_empty() {
        chunks.push(DocumentChunk {
            id: uuid::Uuid::new_v4().to_string(),
            collection_id: collection_id.to_string(),
            content: current_content.trim().to_string(),
            heading: current_heading,
            heading_level: current_level,
            position,
        });
    }

    chunks
}

// ---------------------------------------------------------------------------
// BM25 Scoring
// ---------------------------------------------------------------------------

const K1: f64 = 1.2;
const B: f64 = 0.75;

fn bm25_score_with_idf(
    query_tokens: &[String],
    tf_map: &HashMap<String, f64>,
    dl: f64,
    avg_dl: f64,
    idf_map: &HashMap<String, f64>,
) -> f64 {
    if dl == 0.0 || avg_dl == 0.0 {
        return 0.0;
    }
    let mut score = 0.0;

    for qt in query_tokens {
        let tf = *tf_map.get(qt).unwrap_or(&0.0);
        if tf == 0.0 {
            continue;
        }
        let idf = *idf_map.get(qt).unwrap_or(&0.0);
        let tf_norm = (tf * (K1 + 1.0)) / (tf + K1 * (1.0 - B + B * (dl / avg_dl)));
        score += idf * tf_norm;
    }

    score
}

fn term_frequency(tokens: Vec<String>) -> HashMap<String, f64> {
    let mut map = HashMap::with_capacity(tokens.len());
    for t in tokens {
        *map.entry(t).or_insert(0.0) += 1.0;
    }
    map
}

fn document_frequency<'a>(
    all_tfs: impl IntoIterator<Item = &'a HashMap<String, f64>>,
) -> HashMap<String, f64> {
    let mut df: HashMap<String, f64> = HashMap::new();
    for tf in all_tfs {
        for term in tf.keys() {
            *df.entry(term.clone()).or_insert(0.0) += 1.0;
        }
    }
    df
}

// ---------------------------------------------------------------------------
// Vector Similarity (sparse TF-IDF cosine)
// ---------------------------------------------------------------------------

fn sparse_tfidf_weights(
    tf: &HashMap<String, f64>,
    idf: &HashMap<String, f64>,
) -> HashMap<String, f64> {
    tf.iter()
        .filter_map(|(term, &tf_val)| {
            let idf_val = *idf.get(term)?;
            let w = tf_val * idf_val;
            (w != 0.0).then(|| (term.clone(), w))
        })
        .collect()
}

fn sparse_cosine_similarity(
    query_weights: &HashMap<String, f64>,
    query_norm: f64,
    doc_tf: &HashMap<String, f64>,
    idf: &HashMap<String, f64>,
) -> f64 {
    if query_norm == 0.0 || query_weights.is_empty() || doc_tf.is_empty() {
        return 0.0;
    }
    let mut dot = 0.0;
    for (term, &q_weight) in query_weights {
        if let Some(&doc_tf_val) = doc_tf.get(term) {
            if let Some(&idf_val) = idf.get(term) {
                dot += q_weight * (doc_tf_val * idf_val);
            }
        }
    }
    if dot == 0.0 {
        return 0.0;
    }
    let doc_norm_sq: f64 = doc_tf
        .iter()
        .map(|(term, &tf_val)| {
            let w = tf_val * idf.get(term).copied().unwrap_or(0.0);
            w * w
        })
        .sum();
    let doc_norm = doc_norm_sq.sqrt();
    if doc_norm == 0.0 {
        return 0.0;
    }
    dot / (query_norm * doc_norm)
}

// ---------------------------------------------------------------------------
// Reciprocal Rank Fusion
// ---------------------------------------------------------------------------

fn reciprocal_rank_fusion(rankings: &[Vec<(String, f64)>], k: f64) -> Vec<(String, f64)> {
    let mut scores: HashMap<String, f64> = HashMap::new();

    for ranking in rankings {
        for (rank, (id, _score)) in ranking.iter().enumerate() {
            *scores.entry(id.clone()).or_insert(0.0) += 1.0 / (k + (rank + 1) as f64);
        }
    }

    let mut result: Vec<(String, f64)> = scores.into_iter().collect();
    result.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    result
}

// ---------------------------------------------------------------------------
// Collection & Document DB Operations
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KnowledgeCollection {
    pub id: String,
    pub name: String,
    pub scope: String,
    pub scope_id: String,
    pub document_count: i64,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub chunk_id: String,
    pub collection_id: String,
    pub content: String,
    pub heading: String,
    pub score: f64,
}

pub fn init_rag_tables(conn: &rusqlite::Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS rag_collections (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            scope TEXT NOT NULL DEFAULT 'global',
            scope_id TEXT DEFAULT '',
            document_count INTEGER DEFAULT 0,
            created_at TEXT DEFAULT (datetime('now', 'localtime'))
        );

        CREATE TABLE IF NOT EXISTS rag_chunks (
            id TEXT PRIMARY KEY,
            collection_id TEXT NOT NULL,
            content TEXT NOT NULL,
            heading TEXT DEFAULT '',
            heading_level INTEGER DEFAULT 0,
            position INTEGER DEFAULT 0,
            tokens TEXT DEFAULT '[]',
            FOREIGN KEY (collection_id) REFERENCES rag_collections(id) ON DELETE CASCADE
        );

        CREATE INDEX IF NOT EXISTS idx_rag_chunks_collection ON rag_chunks(collection_id);
        ",
    )
    .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// RAG Commands
// ---------------------------------------------------------------------------

pub fn rag_create_collection(
    db: &Database,
    name: String,
    scope: Option<String>,
    scope_id: Option<String>,
) -> Result<KnowledgeCollection, String> {
    let id = uuid::Uuid::new_v4().to_string();
    let scope = scope.unwrap_or_else(|| "global".into());
    let scope_id = scope_id.unwrap_or_default();

    {
        let conn = db.pool.get().map_err(|e| e.to_string())?;
        conn.execute(
            "INSERT INTO rag_collections (id, name, scope, scope_id) VALUES (?1, ?2, ?3, ?4)",
            params![id, name, scope, scope_id],
        )
        .map_err(|e| e.to_string())?;
    }

    Ok(KnowledgeCollection {
        id,
        name,
        scope,
        scope_id,
        document_count: 0,
        created_at: chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string(),
    })
}

pub fn rag_list_collections(
    db: &Database,
    scope: Option<String>,
    scope_id: Option<String>,
) -> Result<Vec<KnowledgeCollection>, String> {
    let conn = db.pool.get().map_err(|e| e.to_string())?;
    let mut sql =
        "SELECT id, name, scope, scope_id, document_count, created_at FROM rag_collections"
            .to_string();
    let mut conditions = Vec::new();
    let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();

    if let Some(ref s) = scope {
        conditions.push(format!("scope = ?{}", param_values.len() + 1));
        param_values.push(Box::new(s.clone()));
    }
    if let Some(ref sid) = scope_id {
        conditions.push(format!("scope_id = ?{}", param_values.len() + 1));
        param_values.push(Box::new(sid.clone()));
    }

    if !conditions.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&conditions.join(" AND "));
    }
    sql.push_str(" ORDER BY created_at DESC");

    let params: Vec<&dyn rusqlite::types::ToSql> =
        param_values.iter().map(|p| p.as_ref()).collect();
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params.as_slice(), |row| {
            Ok(KnowledgeCollection {
                id: row.get(0)?,
                name: row.get(1)?,
                scope: row.get(2)?,
                scope_id: row.get(3)?,
                document_count: row.get(4)?,
                created_at: row.get(5)?,
            })
        })
        .map_err(|e| e.to_string())?;

    let mut result = Vec::new();
    for row in rows {
        result.push(row.map_err(|e| e.to_string())?);
    }
    Ok(result)
}

pub fn rag_import_document(
    db: &Database,
    collection_id: String,
    content: String,
) -> Result<i64, String> {
    let chunks = chunk_markdown(&content, &collection_id);
    let chunk_count = chunks.len() as i64;

    let conn = db.pool.get().map_err(|e| e.to_string())?;

    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    {
        let mut insert_stmt = tx
            .prepare(
                "INSERT INTO rag_chunks (id, collection_id, content, heading, heading_level, position, tokens) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )
            .map_err(|e| e.to_string())?;
        for chunk in &chunks {
            let tokens = tokenize(&chunk.content);
            let tokens_json = serde_json::to_string(&tokens).map_err(|e| e.to_string())?;
            insert_stmt
                .execute(params![
                    chunk.id,
                    chunk.collection_id,
                    chunk.content,
                    chunk.heading,
                    chunk.heading_level,
                    chunk.position,
                    tokens_json
                ])
                .map_err(|e| e.to_string())?;
        }
    }

    tx.execute(
        "UPDATE rag_collections SET document_count = document_count + 1 WHERE id = ?1",
        params![collection_id],
    )
    .map_err(|e| e.to_string())?;

    tx.commit().map_err(|e| e.to_string())?;
    Ok(chunk_count)
}

pub fn rag_delete_collection(db: &Database, collection_id: String) -> Result<(), String> {
    let conn = db.pool.get().map_err(|e| e.to_string())?;
    conn.execute(
        "DELETE FROM rag_chunks WHERE collection_id = ?1",
        params![collection_id],
    )
    .map_err(|e| e.to_string())?;
    conn.execute(
        "DELETE FROM rag_collections WHERE id = ?1",
        params![collection_id],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

// ---------------------------------------------------------------------------
// RAG Search: BM25 + Vector + RRF
// ---------------------------------------------------------------------------

pub fn rag_search(
    db: &Database,
    query: String,
    collection_ids: Option<Vec<String>>,
    limit: Option<i64>,
) -> Result<Vec<SearchResult>, String> {
    let limit = clamp_rag_limit(limit);
    let query_tokens = tokenize(&query);
    if query_tokens.is_empty() {
        return Ok(Vec::new());
    }

    // 两阶段查询：第一阶段仅读取 (id, tokens) 计算 RRF 排序，避免提前加载 5000 条正文与标题。
    let raw_chunks: Vec<(String, String)> = {
        let conn = db.pool.get().map_err(|e| e.to_string())?;
        let mut sql = "SELECT id, tokens FROM rag_chunks".to_string();
        let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
        if let Some(ref cids) = collection_ids {
            if cids.is_empty() {
                return Ok(Vec::new());
            }
            let placeholders: Vec<String> = cids
                .iter()
                .enumerate()
                .map(|(i, _)| format!("?{}", i + 1))
                .collect();
            sql.push_str(&format!(
                " WHERE collection_id IN ({})",
                placeholders.join(",")
            ));
            for cid in cids {
                param_values.push(Box::new(cid.clone()));
            }
        }

        // 按 position 升序读取，避免 DESC 截断丢弃文档开头核心章节。
        sql.push_str(" ORDER BY position ASC LIMIT 5000");

        let params: Vec<&dyn rusqlite::types::ToSql> =
            param_values.iter().map(|p| p.as_ref()).collect();
        let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params.as_slice(), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| e.to_string())?;

        let mut raw_chunks = Vec::new();
        for row in rows {
            raw_chunks.push(row.map_err(|e| e.to_string())?);
        }
        raw_chunks
    };

    if raw_chunks.is_empty() {
        return Ok(Vec::new());
    }

    struct ScoredDoc {
        id: String,
        dl: f64,
        tf: HashMap<String, f64>,
    }

    let docs: Vec<ScoredDoc> = raw_chunks
        .into_iter()
        .map(|(id, tokens_json)| {
            let tokens: Vec<String> = serde_json::from_str(&tokens_json).unwrap_or_default();
            let dl = tokens.len() as f64;
            let tf = term_frequency(tokens);
            ScoredDoc { id, dl, tf }
        })
        .collect();

    let doc_count = docs.len() as f64;
    let avg_dl = docs.iter().map(|d| d.dl).sum::<f64>() / doc_count;
    let df = document_frequency(docs.iter().map(|d| &d.tf));

    // 预计算 IDF 表，直接消耗 `df` 避免整词表克隆，并同步复用于 BM25 与稀疏向量检索。
    let idf_map: HashMap<String, f64> = df
        .into_iter()
        .map(|(word, df_val)| {
            let idf = ((doc_count - df_val + 0.5) / (df_val + 0.5) + 1.0).ln();
            (word, idf)
        })
        .collect();

    // BM25 ranking
    let mut bm25_ranking: Vec<(String, f64)> = docs
        .iter()
        .map(|doc| {
            let score = bm25_score_with_idf(&query_tokens, &doc.tf, doc.dl, avg_dl, &idf_map);
            (doc.id.clone(), score)
        })
        .filter(|(_, score)| *score > 0.0)
        .collect();
    bm25_ranking.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

    // Sparse TF-IDF vector ranking
    let query_tf = term_frequency(query_tokens);
    let query_weights = sparse_tfidf_weights(&query_tf, &idf_map);
    let query_norm = query_weights.values().map(|w| w * w).sum::<f64>().sqrt();

    let mut vector_ranking: Vec<(String, f64)> = docs
        .iter()
        .map(|doc| {
            let sim = sparse_cosine_similarity(&query_weights, query_norm, &doc.tf, &idf_map);
            (doc.id.clone(), sim)
        })
        .filter(|(_, sim)| *sim > 0.0)
        .collect();
    vector_ranking.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

    // RRF fusion，先截断 Top-K 再按 ID 批量回查展示字段。
    let rankings = vec![bm25_ranking, vector_ranking];
    let top_items: Vec<(String, f64)> = reciprocal_rank_fusion(&rankings, 60.0)
        .into_iter()
        .take(limit as usize)
        .collect();
    if top_items.is_empty() {
        return Ok(Vec::new());
    }

    let mut chunk_map: HashMap<String, (String, String, String)> = {
        let conn = db.pool.get().map_err(|e| e.to_string())?;
        let placeholders: Vec<String> = (1..=top_items.len()).map(|i| format!("?{i}")).collect();
        let sql = format!(
            "SELECT id, collection_id, content, heading FROM rag_chunks WHERE id IN ({})",
            placeholders.join(",")
        );
        let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(
                rusqlite::params_from_iter(top_items.iter().map(|(id, _)| id.as_str())),
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        (
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                        ),
                    ))
                },
            )
            .map_err(|e| e.to_string())?;
        let mut map = HashMap::with_capacity(top_items.len());
        for row in rows {
            let (id, payload) = row.map_err(|e| e.to_string())?;
            map.insert(id, payload);
        }
        map
    };

    let mut results = Vec::with_capacity(top_items.len());
    for (id, score) in top_items {
        if let Some((cid, content, heading)) = chunk_map.remove(&id) {
            results.push(SearchResult {
                chunk_id: id,
                collection_id: cid,
                content,
                heading,
                score,
            });
        }
    }

    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_markdown_flushes_short_sections_before_updating_heading() {
        let md = "# Overview\nShort intro.\n## Install\nRun apt install.\n## Usage\nRun opsbatch.";
        let chunks = chunk_markdown(md, "col-1");
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].heading, "Overview");
        assert_eq!(chunks[0].heading_level, 1);
        assert!(chunks[0].content.contains("Short intro."));
        assert!(!chunks[0].content.contains("Install"));
        assert_eq!(chunks[1].heading, "Install");
        assert_eq!(chunks[1].heading_level, 2);
        assert!(chunks[1].content.contains("Run apt install."));
        assert_eq!(chunks[2].heading, "Usage");
        assert_eq!(chunks[2].heading_level, 2);
        assert!(chunks[2].content.contains("Run opsbatch."));
    }

    #[test]
    fn sparse_tfidf_cosine_matches_dense_formula() {
        let docs = [
            tokenize("nginx reload config"),
            tokenize("systemd service status"),
            tokenize("nginx error log"),
        ];
        let n = docs.len() as f64;
        let tfs: Vec<HashMap<String, f64>> = docs.into_iter().map(term_frequency).collect();
        let df = document_frequency(&tfs);
        let idf: HashMap<String, f64> = df
            .iter()
            .map(|(w, &d)| (w.clone(), ((n - d + 0.5) / (d + 0.5) + 1.0).ln()))
            .collect();
        let q_tf = term_frequency(tokenize("nginx config"));
        let q_w = sparse_tfidf_weights(&q_tf, &idf);
        let q_norm = q_w.values().map(|x| x * x).sum::<f64>().sqrt();

        let sim0 = sparse_cosine_similarity(&q_w, q_norm, &tfs[0], &idf);
        let sim1 = sparse_cosine_similarity(&q_w, q_norm, &tfs[1], &idf);
        let sim2 = sparse_cosine_similarity(&q_w, q_norm, &tfs[2], &idf);
        assert!(sim0 > sim2 && sim2 > 0.0);
        assert_eq!(sim1, 0.0);
    }

    #[test]
    fn chunk_markdown_ignores_headings_inside_fenced_code_blocks() {
        let md = "# Runbook\n```bash\n# comment 1\necho hi\n# comment 2\n```\n## Next\nDone.";
        let chunks = chunk_markdown(md, "col-2");
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].heading, "Runbook");
        assert!(chunks[0].content.contains("# comment 1"));
        assert!(chunks[0].content.contains("# comment 2"));
        assert_eq!(chunks[1].heading, "Next");
    }

    #[test]
    fn chunk_markdown_splits_long_single_line_on_utf8_boundaries() {
        let long_line = "中".repeat(1200);
        let chunks = chunk_markdown(&long_line, "col-3");
        assert!(chunks.len() >= 4, "应按字符边界切分为多段");
        for chunk in &chunks {
            assert!(chunk.content.len() <= 800);
        }
    }
}
