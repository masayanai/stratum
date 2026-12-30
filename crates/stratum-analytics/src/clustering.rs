use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use stratum_types::{
    EventKind, HarnessKind, SessionProfile, SessionSummary, SimilarSession, SimilaritySignature,
    ToolCategory, TrajectoryCluster, TrajectoryEvent, TrajectoryInsights, COHORT_SAMPLE_LIMIT,
};

use crate::util::{
    basename, extract_shell_command, is_result_error, is_verification_command,
    normalize_shell_command, phase_key, truncate_chars,
};

const MAX_TERMS: usize = 96;
const CLUSTER_SIM_THRESHOLD: f32 = 0.20;
const SIMILAR_SESSION_MIN_SCORE: f32 = 0.10;
const MAX_CLUSTERS: usize = 12;

pub(crate) fn compute_similar_sessions(
    target: &SessionProfile,
    candidates: &[SessionProfile],
    limit: usize,
) -> Vec<SimilarSession> {
    if limit == 0 || candidates.is_empty() {
        return Vec::new();
    }
    let docs: Vec<_> = std::iter::once(target)
        .chain(candidates.iter().filter(|c| c.id != target.id))
        .collect();
    let (scores, _) = similarities(&docs, 1);
    let mut scored: Vec<SimilarSession> = docs[1..]
        .iter()
        .zip(&scores[1..])
        .filter(|&(_, &score)| score >= SIMILAR_SESSION_MIN_SCORE)
        .map(|(profile, &score)| SimilarSession {
            session_id: profile.id.clone(),
            score,
        })
        .collect();

    scored.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    scored.truncate(limit);
    scored
}

pub(crate) fn cluster_cohort(mut items: Vec<&SessionProfile>) -> Vec<TrajectoryCluster> {
    // Also protect direct Engine callers that bypass the store's SQL limit.
    if items.len() > COHORT_SAMPLE_LIMIT {
        items.sort_unstable_by_key(|s| (std::cmp::Reverse(s.started_at_ms), s.id.as_str()));
        items.truncate(COHORT_SAMPLE_LIMIT);
    }
    let items = items.as_slice();
    let n = items.len();
    if n == 0 {
        return Vec::new();
    }

    let (sim_matrix, idf_by_term) = similarities(items, n);

    if n == 1 {
        let label = label_cluster(&[0], items, &idf_by_term);
        return vec![TrajectoryCluster {
            label,
            session_ids: vec![items[0].id.clone()],
        }];
    }

    // Deterministic greedy medoid seeding ordered by neighborhood centrality above threshold.
    // Accumulate in exact fixed-point integer units (2^26 is lossless for all f32 in [0.125, 1.0])
    // so incremental O(n^2) decrements have zero floating-point drift and stay permutation-invariant.
    const CENTRALITY_SCALE: f64 = 67_108_864.0;
    let to_units = |s: f32| -> i64 { (f64::from(s) * CENTRALITY_SCALE).round() as i64 };

    let mut centrality: Vec<i64> = vec![0; n];
    for (i, cent_slot) in centrality.iter_mut().enumerate() {
        let row = i * n;
        let mut sum = 0_i64;
        for j in 0..n {
            if j != i {
                let s = sim_matrix[row + j];
                if s >= CLUSTER_SIM_THRESHOLD {
                    sum += to_units(s);
                }
            }
        }
        *cent_slot = sum;
    }

    let mut assigned = vec![false; n];
    let mut unassigned_remaining = n;
    let mut medoids: Vec<usize> = Vec::new();
    let mut newly_assigned: Vec<usize> = Vec::new();

    while unassigned_remaining > 0 {
        let best_seed = (0..n)
            .filter(|&i| !assigned[i])
            .max_by(|&a, &b| {
                centrality[a]
                    .cmp(&centrality[b])
                    .then_with(|| items[b].id.cmp(&items[a].id))
            })
            .unwrap();

        medoids.push(best_seed);
        assigned[best_seed] = true;
        newly_assigned.clear();
        newly_assigned.push(best_seed);

        let seed_row = best_seed * n;
        for j in 0..n {
            if !assigned[j] && sim_matrix[seed_row + j] >= CLUSTER_SIM_THRESHOLD {
                assigned[j] = true;
                newly_assigned.push(j);
            }
        }
        unassigned_remaining -= newly_assigned.len();

        // Incrementally subtract newly assigned neighbors from remaining unassigned nodes.
        // Every node enters `newly_assigned` once across the entire loop -> O(n^2) total work.
        if unassigned_remaining > 0 {
            for &u in &newly_assigned {
                let u_row = u * n;
                for i in 0..n {
                    if !assigned[i] {
                        let s = sim_matrix[u_row + i];
                        if s >= CLUSTER_SIM_THRESHOLD {
                            centrality[i] -= to_units(s);
                        }
                    }
                }
            }
        }
    }

    // 2-pass PAM medoid refinement + assignment to highest-similarity medoid.
    let mut assignments = vec![0_usize; n];
    for _ in 0..2 {
        // Assign every item to its nearest medoid
        for (i, assign_slot) in assignments.iter_mut().enumerate() {
            let row = i * n;
            let mut best_m_idx = 0;
            let mut best_sim = -1.0_f32;
            for (m_pos, &m) in medoids.iter().enumerate() {
                let s = sim_matrix[row + m];
                if s > best_sim || (s == best_sim && items[m].id < items[medoids[best_m_idx]].id) {
                    best_sim = s;
                    best_m_idx = m_pos;
                }
            }
            *assign_slot = best_m_idx;
        }

        // Bucket assignments once per pass in O(n) instead of scanning 0..n per medoid.
        let mut buckets: Vec<Vec<usize>> = vec![Vec::new(); medoids.len()];
        for (i, &m_pos) in assignments.iter().enumerate() {
            buckets[m_pos].push(i);
        }

        // Update each cluster's medoid to maximize intra-cluster similarity sum
        for (m_pos, medoid_slot) in medoids.iter_mut().enumerate() {
            let members = &buckets[m_pos];
            if members.len() <= 1 {
                if let Some(&only) = members.first() {
                    *medoid_slot = only;
                }
                continue;
            }
            let best_member = members
                .iter()
                .map(|&m| {
                    let row = m * n;
                    let sum: i64 = members.iter().map(|&k| to_units(sim_matrix[row + k])).sum();
                    (m, sum)
                })
                .max_by(|&(a, sum_a), &(b, sum_b)| {
                    sum_a
                        .cmp(&sum_b)
                        .then_with(|| items[b].id.cmp(&items[a].id))
                })
                .unwrap()
                .0;
            *medoid_slot = best_member;
        }
    }

    // Detach any item whose similarity to a shifted medoid fell below 0.75 * threshold.
    for i in 0..n {
        let m = medoids[assignments[i]];
        if i != m && sim_matrix[i * n + m] < CLUSTER_SIM_THRESHOLD * 0.75 {
            let new_m_pos = medoids.len();
            medoids.push(i);
            assignments[i] = new_m_pos;
        }
    }

    // Bucket final assignments once in O(n).
    let mut final_buckets: Vec<Vec<usize>> = vec![Vec::new(); medoids.len()];
    for (i, &m_pos) in assignments.iter().enumerate() {
        final_buckets[m_pos].push(i);
    }

    // Collect non-empty clusters with medoid-sorted members and cohesion scores.
    struct RawCluster {
        members: Vec<usize>,
        cohesion: f32,
    }

    let mut raw_clusters: Vec<RawCluster> = Vec::with_capacity(medoids.len());
    for (m_pos, mut members) in final_buckets.into_iter().enumerate() {
        if members.is_empty() {
            continue;
        }
        let medoid = medoids[m_pos];
        let medoid_row = medoid * n;
        members.sort_by(|&a, &b| {
            let sa = if a == medoid {
                2.0
            } else {
                sim_matrix[medoid_row + a]
            };
            let sb = if b == medoid {
                2.0
            } else {
                sim_matrix[medoid_row + b]
            };
            sb.total_cmp(&sa)
                .then_with(|| items[a].id.cmp(&items[b].id))
        });
        let cohesion: f32 = members
            .iter()
            .map(|&i| sim_matrix[medoid_row + i])
            .sum::<f32>()
            / (members.len() as f32);
        raw_clusters.push(RawCluster { members, cohesion });
    }

    raw_clusters.sort_by(|a, b| {
        b.members
            .len()
            .cmp(&a.members.len())
            .then_with(|| b.cohesion.total_cmp(&a.cohesion))
            .then_with(|| items[a.members[0]].id.cmp(&items[b.members[0]].id))
    });
    raw_clusters.truncate(MAX_CLUSTERS);

    // Defer human cluster labeling until after sorting/truncating to MAX_CLUSTERS,
    // and ensure every cluster label is strictly unique (CohortView uses `key={cluster.label}`).
    let mut used_labels: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::with_capacity(raw_clusters.len());

    for rc in raw_clusters {
        let base_label = label_cluster(&rc.members, items, &idf_by_term);
        let label = deduplicate_label(
            &base_label,
            &rc.members,
            items,
            &idf_by_term,
            &mut used_labels,
        );
        let session_ids = rc
            .members
            .iter()
            .map(|&idx| items[idx].id.clone())
            .collect();
        out.push(TrajectoryCluster { label, session_ids });
    }

    out
}

pub(crate) fn extract_signature(
    summary: &SessionSummary,
    events: &[&TrajectoryEvent],
    insights: &TrajectoryInsights,
) -> SimilaritySignature {
    let mut raw_tf: BTreeMap<u64, f32> = BTreeMap::new();
    let mut topic_candidates: BTreeMap<String, f32> = BTreeMap::new();
    let mut cmd_heads: BTreeMap<String, usize> = BTreeMap::new();
    let mut files: BTreeMap<String, usize> = BTreeMap::new();
    let mut has_edit = false;
    let mut has_verify = false;
    let mut has_explore = false;
    let mut has_subagent = summary.subagent_count > 0;

    // 1. Title & UserPrompt lexical + word bigram + char n-gram features
    let title = summary.title.trim();
    if !title.is_empty() && title != summary.native_id {
        ingest_text_ngrams(title, 2.5, &mut raw_tf, &mut topic_candidates);
    }

    let mut prompt_seen = 0_usize;
    for event in events {
        if let EventKind::UserPrompt { content } = &event.kind {
            if prompt_seen < 3 {
                let w = if prompt_seen == 0 { 2.0 } else { 1.0 };
                let bounded = truncate_chars(content, 1024);
                ingest_text_ngrams(&bounded, w, &mut raw_tf, &mut topic_candidates);
                prompt_seen += 1;
            }
        }
    }

    // 2. Tool, Path, Command, Error & Structural Sequence features
    let mut call_failed = HashSet::new();
    for event in events {
        if let EventKind::ToolResult {
            call_id,
            tool_name,
            is_error,
            exit_code,
            output_preview,
            ..
        } = &event.kind
        {
            if is_result_error(*is_error, *exit_code) {
                if !call_id.is_empty() {
                    call_failed.insert(call_id.as_str());
                }
                let tl = tool_name.trim().to_ascii_lowercase();
                if !tl.is_empty() {
                    add_feat(&mut raw_tf, format!("err_tool:{tl}"), 1.8);
                }
                if let Some(first_line) = output_preview
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                {
                    let err_snippet = truncate_chars(first_line, 180);
                    for tok in extract_words(&err_snippet).into_iter().take(8) {
                        if !is_stopword(&tok) {
                            add_feat(&mut raw_tf, format!("err:{tok}"), 1.4);
                        }
                    }
                }
            }
        }
    }

    let mut seq_tokens: Vec<String> = Vec::new();

    for event in events {
        match &event.kind {
            EventKind::Reasoning { .. } => {
                if let Some(&phase) = insights.phases.get(&event.index) {
                    let pk = phase_key(phase);
                    add_feat(&mut raw_tf, format!("phase:{pk}"), 0.7);
                    if seq_tokens.len() < 128 {
                        seq_tokens.push(format!("P:{pk}"));
                    }
                }
            }
            EventKind::ToolCall {
                call_id,
                tool_name,
                category,
                arguments_preview,
                command,
                target_path,
                ..
            } => {
                let failed = call_failed.contains(call_id.as_str());
                let cat_str = category_key(*category);
                add_feat(&mut raw_tf, format!("cat:{cat_str}"), 0.8);

                let tl = tool_name.trim().to_ascii_lowercase();
                if !tl.is_empty() {
                    add_feat(&mut raw_tf, format!("tool:{tl}"), 0.9);
                }

                match category {
                    ToolCategory::FileEdit => has_edit = true,
                    ToolCategory::FileRead | ToolCategory::Search | ToolCategory::Web => {
                        has_explore = true;
                    }
                    ToolCategory::Subagent => has_subagent = true,
                    ToolCategory::Shell => {
                        let raw_cmd = extract_shell_command(command.as_deref(), arguments_preview);
                        if is_verification_command(tool_name, &raw_cmd) {
                            has_verify = true;
                        }
                        if let Some(head) = command_signature(&raw_cmd) {
                            *cmd_heads.entry(head.clone()).or_insert(0) += 1;
                            add_feat(&mut raw_tf, format!("cmd:{head}"), 2.2);
                            for sub in head.split('_') {
                                if sub.len() >= 2 && !is_generic_topic_word(sub) {
                                    *topic_candidates.entry(sub.to_string()).or_insert(0.0) += 1.6;
                                }
                            }
                        }
                    }
                    ToolCategory::Other => {
                        if is_verification_command(tool_name, "") {
                            has_verify = true;
                        }
                    }
                }

                if let Some(path) = target_path.as_deref() {
                    let base = basename(path).to_ascii_lowercase();
                    if !base.is_empty() {
                        *files.entry(base.clone()).or_insert(0) += 1;
                        add_feat(&mut raw_tf, format!("file:{base}"), 2.2);
                        let stem = base.split('.').next().unwrap_or(&base);
                        if stem.len() >= 3 && !is_generic_topic_word(stem) {
                            *topic_candidates.entry(stem.to_string()).or_insert(0.0) += 2.0;
                            ingest_char_fourgrams(stem, 0.5, &mut raw_tf);
                        }
                        if let Some((_, ext)) = base.rsplit_once('.') {
                            if !ext.is_empty() && ext.len() <= 8 {
                                add_feat(&mut raw_tf, format!("ext:{ext}"), 1.1);
                            }
                        }
                    }
                }

                if seq_tokens.len() < 128 {
                    let status_tok = if failed { "err" } else { "ok" };
                    seq_tokens.push(format!("T:{cat_str}:{status_tok}"));
                }
            }
            EventKind::SubagentSpawn { .. } => {
                has_subagent = true;
                add_feat(&mut raw_tf, "cat:subagent".to_string(), 1.2);
            }
            _ => {}
        }
    }

    // Behavioral structural bigrams & trigrams
    for win in seq_tokens.windows(2) {
        add_feat(&mut raw_tf, format!("s2:{}>{}", win[0], win[1]), 1.1);
    }
    for win in seq_tokens.windows(3) {
        add_feat(
            &mut raw_tf,
            format!("s3:{}>{}>{}", win[0], win[1], win[2]),
            0.85,
        );
    }

    // Anomaly signatures
    for anomaly in &insights.anomalies {
        add_feat(&mut raw_tf, format!("anom:{}", anomaly.kind), 2.5);
    }

    // MinHash covers the full feature set. Only the heaviest terms are kept
    // for cosine and label generation, with deterministic tie-breaking.
    let mut terms: Vec<_> = raw_tf.into_iter().collect();
    let minhash = compute_minhash(&terms);
    if terms.len() > MAX_TERMS {
        terms.select_nth_unstable_by(MAX_TERMS, |a, b| {
            b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0))
        });
        terms.truncate(MAX_TERMS);
        terms.sort_unstable_by_key(|&(hash, _)| hash);
        terms.shrink_to_fit();
    }
    for (_, tf) in &mut terms {
        *tf = 1.0 + tf.ln().max(0.0);
    }

    SimilaritySignature {
        minhash,
        terms,
        title: if title == summary.native_id {
            String::new()
        } else {
            truncate_chars(title, 48)
        },
        harness: summary.harness,
        topic_candidates: top_hints(topic_candidates, 12),
        cmd_heads: top_hints(cmd_heads, 4),
        files: top_hints(files, 4),
        has_edit,
        has_verify,
        has_explore,
        has_subagent,
    }
}

fn top_hints<T: PartialOrd>(map: BTreeMap<String, T>, limit: usize) -> BTreeMap<String, T> {
    let mut ranked: Vec<_> = map
        .into_iter()
        .filter(|(term, _)| term.len() <= 96)
        .collect();
    if ranked.len() > limit {
        ranked.select_nth_unstable_by(limit, |a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        ranked.truncate(limit);
    }
    ranked.into_iter().collect()
}

fn ingest_text_ngrams(
    text: &str,
    weight: f32,
    raw_tf: &mut BTreeMap<u64, f32>,
    topic_candidates: &mut BTreeMap<String, f32>,
) {
    let words = extract_words(text);
    let filtered: Vec<String> = words
        .into_iter()
        .filter(|w| w.len() >= 2 && !is_stopword(w))
        .take(64)
        .collect();

    for (idx, w) in filtered.iter().enumerate() {
        add_feat(raw_tf, format!("w:{w}"), weight);
        if !is_generic_topic_word(w) && w.chars().any(|c| !c.is_ascii_digit()) {
            *topic_candidates.entry(w.clone()).or_insert(0.0) += weight;
        }
        if idx < 24 && w.len() >= 4 && w.is_ascii() {
            ingest_char_fourgrams(w, weight * 0.35, raw_tf);
        }
    }

    for pair in filtered.windows(2) {
        add_feat(raw_tf, format!("bg:{}_{}", pair[0], pair[1]), weight * 1.15);
    }

    // Character 3-grams for non-ASCII scripts (e.g. Japanese / Chinese prompts)
    let non_ascii_chars: Vec<char> = text
        .chars()
        .filter(|c| !c.is_ascii() && !c.is_whitespace() && !is_cjk_punct(*c))
        .take(96)
        .collect();
    for tri in non_ascii_chars.windows(3) {
        let gram: String = tri.iter().collect();
        add_feat(raw_tf, format!("cjk:{gram}"), weight * 0.8);
    }
}

fn ingest_char_fourgrams(word: &str, weight: f32, raw_tf: &mut BTreeMap<u64, f32>) {
    let bytes = word.as_bytes();
    if bytes.len() < 4 {
        return;
    }
    for win in bytes.windows(4).take(6) {
        if let Ok(s) = std::str::from_utf8(win) {
            add_feat(raw_tf, format!("c4:{s}"), weight);
        }
    }
}

fn extract_words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();

    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            current.push(ch);
        } else if !current.is_empty() {
            push_split_identifier(&current, &mut out);
            current.clear();
        }
    }
    if !current.is_empty() {
        push_split_identifier(&current, &mut out);
    }
    out
}

fn push_split_identifier(token: &str, out: &mut Vec<String>) {
    let trimmed = token.trim_matches(['_', '-']);
    if trimmed.is_empty() {
        return;
    }
    // Split snake_case, kebab-case, and camelCase into constituent words.
    let mut parts: Vec<String> = Vec::new();
    for seg in trimmed.split(['_', '-']).filter(|s| !s.is_empty()) {
        let mut sub = String::new();
        let mut prev_lower = false;
        for ch in seg.chars() {
            if ch.is_ascii_uppercase() && prev_lower && !sub.is_empty() {
                parts.push(sub.to_ascii_lowercase());
                sub.clear();
            }
            prev_lower = ch.is_ascii_lowercase();
            sub.push(ch);
        }
        if !sub.is_empty() {
            parts.push(sub.to_ascii_lowercase());
        }
    }
    if parts.len() > 1 {
        let joined = trimmed.replace(['_', '-'], "").to_ascii_lowercase();
        if joined.len() >= 4 && joined.len() <= 32 {
            out.push(joined);
        }
    }
    for p in parts {
        if p.len() >= 2 && p.len() <= 32 && !p.chars().all(|c| c.is_ascii_digit()) {
            out.push(p);
        }
    }
}

fn command_signature(raw_cmd: &str) -> Option<String> {
    let norm = normalize_shell_command(raw_cmd);
    let mut iter = norm.split_whitespace();
    let prog_raw = iter.next()?;
    let prog = prog_raw.rsplit('/').next().unwrap_or(prog_raw);
    if prog.is_empty() {
        return None;
    }
    let second = iter.next().unwrap_or("");
    if matches!(
        prog,
        "cargo"
            | "git"
            | "pnpm"
            | "npm"
            | "yarn"
            | "bun"
            | "go"
            | "uv"
            | "ruff"
            | "make"
            | "python"
            | "python3"
    ) && !second.is_empty()
        && !second.starts_with('-')
    {
        let clean_second: String = second
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .take(16)
            .collect();
        if !clean_second.is_empty() {
            return Some(format!("{prog}_{clean_second}"));
        }
    }
    if (prog == "python" || prog == "python3") && second == "-m" {
        if let Some(module) = iter.next() {
            return Some(format!("python_{module}"));
        }
    }
    let clean_prog: String = prog
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(20)
        .collect();
    (!clean_prog.is_empty()).then_some(clean_prog)
}

/// Compare either the target (row zero) to candidates, or all pairs for
/// clustering. Grouping by feature lets us skip disjoint terms completely.
/// Hash order fixes floating-point summation order across input permutations.
fn similarities(docs: &[&SessionProfile], rows: usize) -> (Vec<f32>, HashMap<u64, f32>) {
    let n = docs.len();
    let mut matrix = vec![0.0_f32; rows * n];
    let mut postings = Vec::with_capacity(docs.iter().map(|d| d.signature.terms.len()).sum());
    for (i, doc) in docs.iter().enumerate() {
        for &(hash, tf) in &doc.signature.terms {
            postings.push((hash, i as u32, tf));
        }
    }
    postings.sort_unstable_by_key(|&(hash, i, _)| (hash, i));
    let mut norms = vec![0.0_f32; n];
    // Cluster labels only need IDF values for a handful of candidate words.
    let mut idf = HashMap::new();
    if rows == n {
        for doc in docs {
            for term in doc.signature.topic_candidates.keys() {
                idf.insert(fnv1a_64(format!("w:{term}").as_bytes()), 1.2);
            }
        }
    }
    for shared in postings.chunk_by_mut(|a, b| a.0 == b.0) {
        let scale = ((n as f32 + 1.0) / (shared.len() as f32 + 1.0)).ln() + 1.0;
        if let Some(word_idf) = idf.get_mut(&shared[0].0) {
            *word_idf = scale;
        }
        for (_, i, weight) in shared.iter_mut() {
            *weight *= scale;
            norms[*i as usize] += *weight * *weight;
        }
        for (pos, &(_, i, a)) in shared.iter().enumerate() {
            let i = i as usize;
            if i >= rows {
                break;
            }
            let row = &mut matrix[i * n..][..n];
            for &(_, j, b) in &shared[pos + 1..] {
                row[j as usize] += a * b;
            }
        }
    }
    for norm in &mut norms {
        *norm = norm.sqrt();
    }
    for i in 0..rows {
        matrix[i * n + i] = 1.0;
        if norms[i] == 0.0 {
            continue;
        }
        for j in i + 1..n {
            if norms[j] == 0.0 {
                continue;
            }
            let mh = minhash_jaccard(&docs[i].signature.minhash, &docs[j].signature.minhash);
            let score = if rows > 250 && mh < 0.03 {
                0.0
            } else {
                let cos = (matrix[i * n + j] / (norms[i] * norms[j])).clamp(0.0, 1.0);
                (0.85 * cos + 0.15 * mh).clamp(0.0, 1.0)
            };
            matrix[i * n + j] = score;
            if j < rows {
                matrix[j * n + i] = score;
            }
        }
    }
    (matrix, idf)
}

fn compute_minhash(terms: &[(u64, f32)]) -> [[u64; 32]; 2] {
    if terms.is_empty() {
        return [[0; 32]; 2];
    }
    let mut sig = [[u64::MAX; 32]; 2];
    for (k, slot) in sig.as_flattened_mut().iter_mut().enumerate() {
        let seed = (k as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        for &(hash, _) in terms {
            *slot = (*slot).min(splitmix64(hash ^ seed));
        }
    }
    sig
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

fn minhash_jaccard(a: &[[u64; 32]; 2], b: &[[u64; 32]; 2]) -> f32 {
    let a = a.as_flattened();
    let b = b.as_flattened();
    let matches = a.iter().zip(b).filter(|(a, b)| a == b).count();
    matches as f32 / a.len() as f32
}

fn label_cluster(
    members: &[usize],
    items: &[&SessionProfile],
    idf_by_term: &HashMap<u64, f32>,
) -> String {
    let m_len = members.len();

    // 1. Aggregate anomaly presence across cluster members
    let mut anomaly_session_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for &idx in members {
        for kind in items[idx].anomaly_counts.keys() {
            *anomaly_session_counts.entry(kind.as_str()).or_default() += 1;
        }
    }

    let dominant_anomaly = anomaly_session_counts
        .into_iter()
        .filter(|&(_, cnt)| cnt * 2 >= m_len && cnt >= 1)
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(a.0)))
        .map(|(k, _)| k);

    // 2. Aggregate top command signatures & domain topic terms
    let top_terms = ranked_cluster_topics(members, items, idf_by_term);
    let primary_cmd = top_command_phrase(members, items);

    if let Some(anom_kind) = dominant_anomaly {
        let hint = primary_cmd
            .as_deref()
            .or_else(|| top_terms.first().map(String::as_str));
        return match anom_kind {
            "repeated_shell_failure" => match hint {
                Some(h) if !h.to_ascii_lowercase().contains("shell") => {
                    format!("Repeated {} failure loop", lower_unless_proper(h))
                }
                _ => "Repeated shell failure loop".to_string(),
            },
            "edit_test_loop" => match hint {
                Some(h) if !h.to_ascii_lowercase().contains("test") => {
                    format!("{} edit & test failure loop", capitalize_phrase(h))
                }
                _ => "Repeated edit & test failure loop".to_string(),
            },
            "exploration_stall" => match top_terms.first() {
                Some(t) => format!("{} exploration stall", capitalize_phrase(t)),
                None => "Extended exploration stall".to_string(),
            },
            "unverified_edit" => match top_terms.first() {
                Some(t) => format!("Unverified {} edits", lower_unless_proper(t)),
                None => "Unverified file edits".to_string(),
            },
            "error_burst" => match hint {
                Some(h) => format!("{} tool error burst", capitalize_phrase(h)),
                None => "Multi-tool error burst".to_string(),
            },
            _ => "Behavioral warning cluster".to_string(),
        };
    }

    // 3. Normal cluster: combine strongest topic/command phrase with workflow archetype
    let edit_count = members
        .iter()
        .filter(|&&i| items[i].signature.has_edit)
        .count();
    let verify_count = members
        .iter()
        .filter(|&&i| items[i].signature.has_verify)
        .count();
    let subagent_count = members
        .iter()
        .filter(|&&i| items[i].signature.has_subagent)
        .count();
    let explore_count = members
        .iter()
        .filter(|&&i| items[i].signature.has_explore)
        .count();

    let has_edit = edit_count * 2 >= m_len && edit_count > 0;
    let has_verify = verify_count * 2 >= m_len && verify_count > 0;
    let has_subagent = subagent_count * 2 >= m_len && subagent_count > 0;
    let has_explore = explore_count * 2 >= m_len && explore_count > 0;

    let topic_phrase = build_topic_phrase(&top_terms, primary_cmd.as_deref());

    if let Some(topic) = topic_phrase {
        let topic_cap = capitalize_phrase(&topic);
        let topic_low = topic.to_ascii_lowercase();
        if has_edit && has_verify {
            return format!("{topic_cap} fix & verification");
        }
        if has_edit && has_subagent {
            return format!("{topic_cap} edits & delegation");
        }
        if has_edit {
            return format!("{topic_cap} implementation & edits");
        }
        if has_verify {
            if topic_low.contains("test")
                || topic_low.contains("check")
                || topic_low.contains("clippy")
            {
                return format!("{topic_cap} verification");
            }
            return format!("{topic_cap} test & verification");
        }
        if has_subagent {
            return format!("{topic_cap} subagent delegation");
        }
        if has_explore {
            return format!("{topic_cap} exploration & analysis");
        }
        return format!("{topic_cap} workflow");
    }

    // Fallback when trajectory has minimal lexical tokens (e.g. empty or synthetic trace)
    let first_title = items[members[0]].signature.title.trim();
    if !first_title.is_empty() {
        return first_title.to_owned();
    }
    if has_edit && has_verify {
        "Code edit & verification".to_string()
    } else if has_edit {
        "File implementation & edits".to_string()
    } else if has_explore {
        "Codebase exploration".to_string()
    } else {
        format!(
            "{} trajectories",
            harness_display(items[members[0]].signature.harness)
        )
    }
}

fn ranked_cluster_topics(
    members: &[usize],
    items: &[&SessionProfile],
    idf_by_term: &HashMap<u64, f32>,
) -> Vec<String> {
    let mut scores: BTreeMap<String, (usize, f32)> = BTreeMap::new();
    for &idx in members {
        for (term, &weight) in &items[idx].signature.topic_candidates {
            if is_generic_topic_word(term) || term.len() < 2 {
                continue;
            }
            let hash = fnv1a_64(format!("w:{term}").as_bytes());
            let idf = idf_by_term.get(&hash).copied().unwrap_or(1.2);
            let entry = scores.entry(term.clone()).or_insert((0, 0.0));
            entry.0 += 1;
            entry.1 += weight * idf;
        }
    }

    let mut ranked: Vec<(String, usize, f32)> = scores
        .into_iter()
        .map(|(t, (doc_cnt, score))| {
            // Reward terms shared across multiple members of the cluster
            let coverage_boost = 1.0 + (doc_cnt as f32 / members.len().max(1) as f32);
            (t, doc_cnt, score * coverage_boost)
        })
        .collect();

    ranked.sort_by(|a, b| b.2.total_cmp(&a.2).then_with(|| a.0.cmp(&b.0)));

    let mut chosen: Vec<String> = Vec::new();
    for (term, _, _) in ranked {
        let formatted = format_domain_word(&term);
        let f_low = formatted.to_ascii_lowercase();
        let t_low = term.to_ascii_lowercase();
        // Skip near-duplicates and formatted aliases (e.g. "rusqlite" + "sqlite" -> "SQLite")
        if chosen.iter().any(|c| {
            let c_low = c.to_ascii_lowercase();
            c_low == f_low
                || c_low.contains(&t_low)
                || t_low.contains(&c_low)
                || c_low.contains(&f_low)
                || f_low.contains(&c_low)
        }) {
            continue;
        }
        chosen.push(formatted);
        if chosen.len() >= 3 {
            break;
        }
    }
    chosen
}

fn top_command_phrase(members: &[usize], items: &[&SessionProfile]) -> Option<String> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for &idx in members {
        for (cmd, &c) in &items[idx].signature.cmd_heads {
            *counts.entry(cmd.as_str()).or_insert(0) += c;
        }
    }
    let (best_cmd, _) = counts
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(a.0)))?;

    let human = match best_cmd {
        "cargo_test" | "cargo_nextest" => "Cargo test",
        "cargo_clippy" => "Cargo clippy",
        "cargo_check" => "Cargo check",
        "cargo_build" => "Cargo build",
        "pytest" | "python_pytest" => "Pytest",
        "python_unittest" => "Python unittest",
        "pnpm_test" | "npm_test" | "yarn_test" | "bun_test" | "vitest" => "Vitest",
        "pnpm_build" | "npm_build" | "yarn_build" => "Frontend build",
        "go_test" => "Go test",
        "tsc" => "TypeScript check",
        _ => return None,
    };
    Some(human.to_string())
}

fn build_topic_phrase(top_terms: &[String], cmd_phrase: Option<&str>) -> Option<String> {
    if let Some(cmd) = cmd_phrase {
        if let Some(first_term) = top_terms.first() {
            let cmd_low = cmd.to_ascii_lowercase();
            let term_low = first_term.to_ascii_lowercase();
            if !cmd_low.contains(&term_low) && !term_low.contains(&cmd_low) {
                return Some(format!("{first_term} & {}", lower_unless_proper(cmd)));
            }
        }
        return Some(cmd.to_string());
    }
    match top_terms.len() {
        0 => None,
        1 => Some(top_terms[0].clone()),
        _ => Some(format!(
            "{} {}",
            top_terms[0],
            lower_unless_proper(&top_terms[1])
        )),
    }
}

fn deduplicate_label(
    base: &str,
    members: &[usize],
    items: &[&SessionProfile],
    idf_by_term: &HashMap<u64, f32>,
    used: &mut BTreeSet<String>,
) -> String {
    if used.insert(base.to_string()) {
        return base.to_string();
    }

    // Try disambiguating by top touched filename first
    let mut file_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for &i in members {
        for (f, &cnt) in &items[i].signature.files {
            *file_counts.entry(f.as_str()).or_insert(0) += cnt;
        }
    }
    if let Some((best_file, _)) = file_counts
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(a.0)))
    {
        if !base.to_ascii_lowercase().contains(best_file) {
            let candidate = format!("{base} ({best_file})");
            if used.insert(candidate.clone()) {
                return candidate;
            }
        }
    }

    // Next try secondary topic term
    for term in ranked_cluster_topics(members, items, idf_by_term) {
        if !base
            .to_ascii_lowercase()
            .contains(&term.to_ascii_lowercase())
        {
            let candidate = format!("{base} ({term})");
            if used.insert(candidate.clone()) {
                return candidate;
            }
        }
    }

    // Next try harness name
    let harness = harness_display(items[members[0]].signature.harness);
    let harness_cand = format!("{base} ({harness})");
    if used.insert(harness_cand.clone()) {
        return harness_cand;
    }

    let mut n = 2_usize;
    loop {
        let numbered = format!("{base} #{n}");
        if used.insert(numbered.clone()) {
            return numbered;
        }
        n += 1;
    }
}

fn format_domain_word(word: &str) -> String {
    match word.to_ascii_lowercase().as_str() {
        "sqlite" | "rusqlite" => "SQLite".to_string(),
        "fts" | "fts5" => "FTS5".to_string(),
        "sql" => "SQL".to_string(),
        "json" => "JSON".to_string(),
        "jsonl" => "JSONL".to_string(),
        "parquet" => "Parquet".to_string(),
        "api" => "API".to_string(),
        "ipc" => "IPC".to_string(),
        "ui" => "UI".to_string(),
        "ux" => "UX".to_string(),
        "css" => "CSS".to_string(),
        "html" => "HTML".to_string(),
        "cli" => "CLI".to_string(),
        "tts" => "TTS".to_string(),
        "llm" => "LLM".to_string(),
        "tfidf" => "TF-IDF".to_string(),
        "minhash" => "MinHash".to_string(),
        "jwt" => "JWT".to_string(),
        "oauth" => "OAuth".to_string(),
        "http" | "https" => "HTTP".to_string(),
        "url" => "URL".to_string(),
        "utf8" => "UTF-8".to_string(),
        "zstd" => "Zstd".to_string(),
        "hf" => "HF".to_string(),
        "swe" => "SWE".to_string(),
        "cargo" => "Cargo".to_string(),
        "rust" | "rustc" => "Rust".to_string(),
        "python" | "python3" => "Python".to_string(),
        "pytest" => "Pytest".to_string(),
        "vitest" => "Vitest".to_string(),
        "react" => "React".to_string(),
        "typescript" | "tsx" => "TypeScript".to_string(),
        "javascript" => "JavaScript".to_string(),
        "tauri" => "Tauri".to_string(),
        "codex" => "Codex".to_string(),
        "claude" => "Claude".to_string(),
        "opencode" => "OpenCode".to_string(),
        "deepseek" | "dsh" => "DeepSeek".to_string(),
        "git" => "Git".to_string(),
        "github" => "GitHub".to_string(),
        other => other.to_string(),
    }
}

fn is_proper_term(word: &str) -> bool {
    word.chars().skip(1).any(|c| c.is_ascii_uppercase())
        || matches!(
            word,
            "Cargo"
                | "Rust"
                | "Python"
                | "Pytest"
                | "Vitest"
                | "React"
                | "Tauri"
                | "Codex"
                | "Claude"
                | "Git"
                | "Parquet"
                | "Zstd"
        )
}

fn lower_unless_proper(phrase: &str) -> String {
    phrase
        .split_whitespace()
        .map(|w| {
            let formatted = format_domain_word(w);
            if is_proper_term(&formatted) {
                formatted
            } else {
                w.to_ascii_lowercase()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn capitalize_phrase(phrase: &str) -> String {
    let mut chars = phrase.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut out = String::new();
    for ch in first.to_uppercase() {
        out.push(ch);
    }
    out.push_str(chars.as_str());
    out
}

fn harness_display(harness: HarnessKind) -> &'static str {
    match harness {
        HarnessKind::Codex => "Codex",
        HarnessKind::ClaudeCode => "Claude Code",
        HarnessKind::OpenCode => "OpenCode",
        HarnessKind::Pi => "Pi",
        HarnessKind::MiniSweAgent => "mini-swe-agent",
        HarnessKind::DeepseekHarness => "DeepSeek Harness",
        HarnessKind::Grok => "Grok",
        HarnessKind::HfDataset => "Dataset",
    }
}

fn category_key(category: ToolCategory) -> &'static str {
    match category {
        ToolCategory::Shell => "shell",
        ToolCategory::FileRead => "file_read",
        ToolCategory::FileEdit => "file_edit",
        ToolCategory::Search => "search",
        ToolCategory::Subagent => "subagent",
        ToolCategory::Web => "web",
        ToolCategory::Other => "other",
    }
}

fn add_feat(map: &mut BTreeMap<u64, f32>, key: String, delta: f32) {
    *map.entry(fnv1a_64(key.as_bytes())).or_insert(0.0) += delta;
}

fn is_cjk_punct(ch: char) -> bool {
    matches!(
        ch,
        '。' | '、'
            | '，'
            | '．'
            | '「'
            | '」'
            | '『'
            | '』'
            | '（'
            | '）'
            | '【'
            | '】'
            | '・'
            | '：'
            | '；'
            | '！'
            | '？'
    )
}

fn is_stopword(word: &str) -> bool {
    matches!(
        word,
        "the"
            | "and"
            | "for"
            | "with"
            | "that"
            | "this"
            | "from"
            | "into"
            | "have"
            | "has"
            | "had"
            | "will"
            | "would"
            | "could"
            | "should"
            | "can"
            | "are"
            | "was"
            | "were"
            | "been"
            | "being"
            | "not"
            | "but"
            | "you"
            | "your"
            | "our"
            | "their"
            | "they"
            | "them"
            | "what"
            | "when"
            | "where"
            | "which"
            | "who"
            | "how"
            | "why"
            | "all"
            | "any"
            | "some"
            | "more"
            | "most"
            | "other"
            | "such"
            | "only"
            | "own"
            | "same"
            | "so"
            | "than"
            | "too"
            | "very"
            | "just"
            | "now"
            | "also"
            | "then"
            | "there"
            | "here"
            | "out"
            | "about"
            | "after"
            | "before"
            | "over"
            | "under"
            | "again"
            | "each"
            | "make"
            | "made"
            | "using"
            | "use"
            | "used"
            | "please"
            | "let"
            | "lets"
            | "need"
            | "needs"
            | "ensure"
    )
}

fn is_generic_topic_word(word: &str) -> bool {
    is_stopword(word)
        || matches!(
            word,
            "fix"
                | "fixed"
                | "fixing"
                | "implement"
                | "implemented"
                | "implementation"
                | "update"
                | "updated"
                | "add"
                | "added"
                | "change"
                | "changed"
                | "modify"
                | "modified"
                | "edit"
                | "edited"
                | "write"
                | "read"
                | "run"
                | "running"
                | "check"
                | "verify"
                | "test"
                | "tests"
                | "file"
                | "files"
                | "src"
                | "lib"
                | "main"
                | "mod"
                | "index"
                | "app"
                | "code"
                | "bug"
                | "issue"
                | "error"
                | "errors"
                | "problem"
                | "task"
                | "work"
                | "new"
                | "get"
                | "set"
                | "true"
                | "false"
                | "null"
                | "none"
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;

    #[test]
    fn sparse_cosine_matches_hand_calculation_and_gates_only_large_clusters() {
        let empty = Engine
            .precompute(&SessionSummary::new(HarnessKind::Pi, "x", ""), &[])
            .1;
        let mut a = empty.clone();
        let mut b = empty.clone();
        let mut c = empty;
        // Term 1 is shared. The remaining terms each occur once.
        a.signature.terms = vec![(1, 2.0), (2, 1.0)];
        b.signature.terms = vec![(1, 1.0), (3, 2.0)];
        c.signature.terms = vec![(4, 1.0)];
        a.signature.minhash = [[1; 32]; 2];
        b.signature.minhash = [[2; 32]; 2];
        b.signature.minhash[0] = [1; 32];
        c.signature.minhash = [[3; 32]; 2];
        let shared = 1.0 + (4.0_f32 / 3.0).ln();
        let unique = 1.0 + 2.0_f32.ln();
        let norm_a = (4.0 * shared * shared + unique * unique).sqrt();
        let norm_b = (shared * shared + 4.0 * unique * unique).sqrt();
        let expected = 0.85 * 2.0 * shared * shared / (norm_a * norm_b) + 0.15 * 0.5;
        let docs = [&a, &b, &c];
        let (scores, _) = similarities(&docs, 3);
        assert!((scores[1] - expected).abs() < 1e-6);
        assert_eq!(scores[1], scores[3]);
        assert_eq!(scores[2], 0.0);
        assert_eq!(scores[..3], similarities(&docs, 1).0);

        // One matching hash out of 64 falls below the 0.03 gate.
        b.signature.minhash[0] = [2; 32];
        b.signature.minhash[0][0] = 1;
        let mut docs = vec![&a, &b];
        docs.resize(251, &c);
        assert!(similarities(&docs[..250], 250).0[1] > 0.0);
        assert_eq!(similarities(&docs, 251).0[1], 0.0);
        assert!(similarities(&docs, 1).0[1] > 0.0);
    }
}
