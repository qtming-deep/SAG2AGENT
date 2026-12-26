//! SAG2 多跳检索：BM25 候选、句级词项激活、逐词扩展与上下文 JEV 重评分。

use std::collections::{HashMap, HashSet};

use sag2agent_core::domain::retrieval::RetrievalMode;
use sag2agent_core::domain::text::{is_cjk, query_terms, split_camel_case, split_sentences};
use sag2agent_core::error::{DecisionError, RetrievalError};
use sag2agent_core::ports::repository::{Bm25Weights, SearchHit, SearchRequest};
use sag2agent_core::ports::retrieval::{
    AsyncSearchIndex, DecisionCandidate, DecisionContextPassage, DecisionRequest, DecisionScore,
    DecisionUsage, EvidenceJudge, RetrievalExecution, TermStatistics,
};

const MAX_INITIAL_QUERY_TERMS: usize = 80;

/// SAG2 论文 Algorithm 1 的有界参数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sag2Config {
    /// 初始 BM25 候选上限 B。
    pub candidate_limit: usize,
    /// 每轮最多选择的种子数 K。
    pub seed_limit: usize,
    /// 每轮最多激活的扩展词项数 L。
    pub term_limit: usize,
    /// 每轮保护的初始 BM25 结果数 F。
    pub protected_limit: usize,
    /// BM25 之后最多的扩展轮数 H。
    pub expansion_rounds: usize,
    /// 每个扩展词项最多返回的候选数。
    pub per_term_limit: usize,
    /// 最终重评分轮每次最多接收的新候选数。
    pub final_incoming_limit: usize,
    /// 每题最多完成的候选判断数。
    pub judgment_budget: usize,
    /// 单个 System One 请求中的候选数上限。
    pub model_batch_size: usize,
}

impl Default for Sag2Config {
    fn default() -> Self {
        Self {
            candidate_limit: 100,
            seed_limit: 10,
            term_limit: 20,
            protected_limit: 5,
            expansion_rounds: 2,
            per_term_limit: 100,
            final_incoming_limit: 20,
            judgment_budget: 340,
            model_batch_size: 32,
        }
    }
}

impl Sag2Config {
    /// 从环境变量读取预算覆盖值；未设置或无法解析的条目保持论文默认值。
    ///
    /// 支持的变量：`SAG2AGENT_SAG2_CANDIDATE_LIMIT`、`_SEED_LIMIT`、`_TERM_LIMIT`、
    /// `_PROTECTED_LIMIT`、`_EXPANSION_ROUNDS`、`_PER_TERM_LIMIT`、
    /// `_FINAL_INCOMING_LIMIT`、`_JUDGMENT_BUDGET`、`_MODEL_BATCH_SIZE`。
    /// 读取到的值仍会被 [`Sag2Retriever::new`] 限制在论文与协议的硬上限内。
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let defaults = Self::default();
        let read = |name: &str, default: usize| {
            lookup(name)
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(default)
        };
        Self {
            candidate_limit: read("SAG2AGENT_SAG2_CANDIDATE_LIMIT", defaults.candidate_limit),
            seed_limit: read("SAG2AGENT_SAG2_SEED_LIMIT", defaults.seed_limit),
            term_limit: read("SAG2AGENT_SAG2_TERM_LIMIT", defaults.term_limit),
            protected_limit: read("SAG2AGENT_SAG2_PROTECTED_LIMIT", defaults.protected_limit),
            expansion_rounds: read("SAG2AGENT_SAG2_EXPANSION_ROUNDS", defaults.expansion_rounds),
            per_term_limit: read("SAG2AGENT_SAG2_PER_TERM_LIMIT", defaults.per_term_limit),
            final_incoming_limit: read(
                "SAG2AGENT_SAG2_FINAL_INCOMING_LIMIT",
                defaults.final_incoming_limit,
            ),
            judgment_budget: read("SAG2AGENT_SAG2_JUDGMENT_BUDGET", defaults.judgment_budget),
            model_batch_size: read("SAG2AGENT_SAG2_MODEL_BATCH_SIZE", defaults.model_batch_size),
        }
    }
}

/// 论文默认的一次 SAG2 检索流程。
pub struct Sag2Retriever<'a> {
    index: &'a dyn AsyncSearchIndex,
    judge: &'a dyn EvidenceJudge,
    config: Sag2Config,
}

impl<'a> Sag2Retriever<'a> {
    /// 创建检索器，并把可配置预算限制在论文与服务协议的硬上限内。
    #[must_use]
    pub fn new(
        index: &'a dyn AsyncSearchIndex,
        judge: &'a dyn EvidenceJudge,
        mut config: Sag2Config,
    ) -> Self {
        let defaults = Sag2Config::default();
        config.candidate_limit = config.candidate_limit.clamp(1, defaults.candidate_limit);
        config.seed_limit = config.seed_limit.clamp(1, defaults.seed_limit);
        config.term_limit = config.term_limit.clamp(1, defaults.term_limit);
        config.protected_limit = config.protected_limit.min(config.candidate_limit);
        config.expansion_rounds = config.expansion_rounds.min(defaults.expansion_rounds);
        config.per_term_limit = config.per_term_limit.clamp(1, defaults.per_term_limit);
        config.final_incoming_limit = config
            .final_incoming_limit
            .clamp(1, defaults.final_incoming_limit);
        config.judgment_budget = config.judgment_budget.clamp(1, defaults.judgment_budget);
        config.model_batch_size = config.model_batch_size.clamp(1, 32);
        Self {
            index,
            judge,
            config,
        }
    }

    /// 执行 bounded SAG2；模型或扩展失败时返回明确标记的 BM25 回退结果。
    ///
    /// # Errors
    ///
    /// 查询没有可检索词项时返回 [`RetrievalError::InvalidQuery`]；初始索引访问失败时返回
    /// [`RetrievalError::Index`]。后续 JEV 或多跳扩展失败会返回明确标记的 BM25 结果。
    pub async fn retrieve(
        &self,
        snapshot_id: &str,
        question: &str,
    ) -> Result<RetrievalExecution, RetrievalError> {
        let terms = query_terms(question, MAX_INITIAL_QUERY_TERMS);
        if terms.is_empty() {
            return Err(RetrievalError::InvalidQuery);
        }
        let initial = self
            .index
            .search(SearchRequest {
                snapshot_id: snapshot_id.to_string(),
                match_expression: match_expression(&terms),
                weights: Bm25Weights::default(),
                limit: self.config.candidate_limit,
            })
            .await
            .map_err(|error| RetrievalError::Index(error.to_string()))?;
        if initial.is_empty() {
            return Ok(RetrievalExecution::bm25(initial));
        }

        let mut state = RunState::new(initial, self.config.protected_limit);
        let initial_candidates = state
            .initial_ids
            .iter()
            .filter_map(|id| state.hits.get(id))
            .map(decision_candidate)
            .collect();
        let initial_scores = match self
            .score(question, Vec::new(), initial_candidates, &mut state)
            .await
        {
            Ok(scores) => scores,
            Err(error) => return Ok(state.bm25_fallback(&error.to_string())),
        };
        state.update_ranking(initial_scores);

        for round in 1..=self.config.expansion_rounds {
            match self
                .expand_round(snapshot_id, question, round, &mut state)
                .await
            {
                Ok(true) => {}
                Ok(false) => break,
                Err(error) if state.rounds > 0 && !state.ranking.is_empty() => {
                    return Ok(state.partial_sag2(&error));
                }
                Err(error) => return Ok(state.bm25_fallback(&error)),
            }
        }

        let mut hits: Vec<_> = state
            .ranking
            .iter()
            .map(|candidate| candidate.hit.clone())
            .collect();
        hits.truncate(self.config.candidate_limit);
        Ok(RetrievalExecution {
            hits,
            mode: RetrievalMode::Sag2Jev,
            complete: true,
            rounds: state.rounds,
            judgments: state.judgments,
            model_requests: state.model_requests,
            message: None,
            usage: state.usage,
        })
    }

    async fn expand_round(
        &self,
        snapshot_id: &str,
        question: &str,
        round: usize,
        state: &mut RunState,
    ) -> Result<bool, String> {
        let seeds = state.next_seeds(self.config.seed_limit);
        if seeds.is_empty() {
            return Ok(false);
        }
        let terms = self
            .expansion_terms_cached(
                snapshot_id,
                question,
                &seeds,
                &state.visited,
                &mut state.title_counts,
            )
            .await
            .map_err(|error| error.to_string())?;
        if terms.is_empty() {
            return Ok(false);
        }
        for seed in &seeds {
            state.expanded.insert(seed.hit.chunk_id.clone());
            if !state.accumulated_seeds.contains(&seed.hit.chunk_id) {
                state.accumulated_seeds.push(seed.hit.chunk_id.clone());
            }
        }

        let expansion_lists = self
            .retrieve_terms(snapshot_id, question, &terms, &state.visited)
            .await
            .map_err(|error| error.to_string())?;
        let mut incoming = interleave(&expansion_lists, self.config.candidate_limit);
        incoming.retain(|hit| !state.visited.contains(&hit.chunk_id));
        if incoming.is_empty() {
            return Ok(false);
        }
        for hit in &incoming {
            state.remember(hit.clone());
        }

        let mut pool_ids = state.protected.clone();
        pool_ids.extend(state.accumulated_seeds.iter().cloned());
        pool_ids.extend(incoming.iter().map(|hit| hit.chunk_id.clone()));
        deduplicate(&mut pool_ids);

        let prior_ranking = state.ranking.clone();
        let (scoring_ids, context_ids): (Vec<String>, Vec<(String, Option<f64>)>) =
            if round == self.config.expansion_rounds {
                final_scoring_pool(
                    &pool_ids,
                    &prior_ranking,
                    state,
                    self.config.final_incoming_limit,
                    self.config.seed_limit,
                )
            } else {
                let context = state
                    .accumulated_seeds
                    .iter()
                    .map(|id| (id.clone(), None))
                    .chain(
                        incoming
                            .iter()
                            .take(self.config.seed_limit)
                            .map(|hit| (hit.chunk_id.clone(), None)),
                    )
                    .collect();
                (pool_ids, context)
            };
        if scoring_ids.is_empty() {
            return Ok(false);
        }
        let candidates = scoring_ids
            .iter()
            .filter_map(|id| state.hits.get(id))
            .map(decision_candidate)
            .collect();
        let context = context_ids
            .iter()
            .filter_map(|(id, score)| state.hits.get(id).map(|hit| (hit, *score)))
            .map(|(hit, score)| DecisionContextPassage {
                id: hit.chunk_id.clone(),
                source_url: hit.source_url.clone(),
                heading_path: hit.heading_path.clone(),
                content: hit.content.clone(),
                prior_score: score,
            })
            .collect();
        let scores = self
            .score(question, context, candidates, state)
            .await
            .map_err(|error| error.to_string())?;
        state.update_ranking(scores);
        Ok(round < self.config.expansion_rounds)
    }

    #[cfg(test)]
    async fn expansion_terms(
        &self,
        snapshot_id: &str,
        question: &str,
        seeds: &[ScoredCandidate],
        visited: &HashSet<String>,
    ) -> Result<Vec<ActivatedTerm>, RetrievalError> {
        let mut cache = None;
        self.expansion_terms_cached(snapshot_id, question, seeds, visited, &mut cache)
            .await
    }

    async fn expansion_terms_cached(
        &self,
        snapshot_id: &str,
        question: &str,
        seeds: &[ScoredCandidate],
        visited: &HashSet<String>,
        title_cache: &mut Option<
            std::sync::Arc<std::collections::BTreeMap<String, (usize, usize)>>,
        >,
    ) -> Result<Vec<ActivatedTerm>, RetrievalError> {
        let question_tokens = sentence_tokens(question);
        let mut terms = Vec::new();
        for seed in seeds {
            for sentence in split_sentences(&seed.hit.content) {
                terms.extend(expansion_terms_in_sentence(sentence));
            }
        }
        let mut terms: Vec<String> = terms.iter().map(|term| fold_diacritics(term)).collect();
        terms.extend(question_tokens.iter().map(|term| fold_diacritics(term)));
        deduplicate(&mut terms);
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let statistics = self
            .index
            .term_statistics(snapshot_id.to_string(), terms.clone())
            .await
            .map_err(|error| RetrievalError::Index(error.to_string()))?;
        let mut stats: HashMap<String, TermStatistics> = statistics
            .into_iter()
            .map(|stat| {
                let folded = fold_diacritics(&stat.term);
                TermStatistics {
                    term: folded.clone(),
                    document_frequency: stat.document_frequency,
                    document_count: stat.document_count,
                }
            })
            .map(|stat| (stat.term.clone(), stat))
            .collect();

        // 同一题目的多轮扩展共用一次语料标题读取结果。
        let title_counts = if let Some(cached) = title_cache.as_ref() {
            std::sync::Arc::clone(cached)
        } else {
            let fetched = std::sync::Arc::new(self.corpus_title_counts(snapshot_id).await?);
            *title_cache = Some(std::sync::Arc::clone(&fetched));
            fetched
        };
        let title_set: HashSet<String> = title_counts.keys().cloned().collect();
        let terms = self
            .repair_expansion_terms(
                snapshot_id,
                terms,
                &question_tokens,
                &mut stats,
                visited,
                Some(&title_counts),
            )
            .await?;
        let activation_terms = terms
            .iter()
            .map(|term| fold_diacritics(term))
            .collect::<Vec<_>>();
        Ok(self.rank_activated_terms(
            seeds,
            &question_tokens,
            &activation_terms,
            &stats,
            &title_set,
        ))
    }

    /// 论文 Appendix D：标题派生别名修复与最长语料标题子短语替换，均不使用模型生成别名。
    async fn repair_expansion_terms(
        &self,
        snapshot_id: &str,
        terms: Vec<String>,
        question_tokens: &[String],
        stats: &mut HashMap<String, TermStatistics>,
        visited: &HashSet<String>,
        title_counts: Option<&std::collections::BTreeMap<String, (usize, usize)>>,
    ) -> Result<Vec<String>, RetrievalError> {
        let fetched;
        let title_counts = if let Some(title_counts) = title_counts {
            title_counts
        } else {
            fetched = self.corpus_title_counts(snapshot_id).await?;
            &fetched
        };
        if title_counts.is_empty() {
            return Ok(stats
                .iter()
                .filter(|(_, stat)| stat.document_frequency > 0)
                .map(|(term, _)| term.clone())
                .collect());
        }
        for (title, (document_frequency, document_count)) in title_counts {
            if *document_frequency > 0 {
                stats.insert(
                    title.clone(),
                    TermStatistics {
                        term: title.clone(),
                        document_frequency: *document_frequency,
                        document_count: *document_count,
                    },
                );
            }
        }
        // 仅把「本题候选词 + 问题词 + 与二者相关的语料标题」作为多词别名修复候选；
        // 原实现扫描全库 2,500+ 标题并对每个多词标题串行执行 FTS 查询，
        // 导致单题扩展耗时 200s+，且绝大多数标题与当前问题无关。
        // 仅处理与问题/种子词共享实义词的候选：全库标题作为合法词表参与别名替换，
        // 但不需要对每个多词标题执行 FTS 存在性查询（原实现 2,600+ 次串行查询导致 200s+ 卡顿）。
        let mut query_terms: Vec<String> = terms
            .iter()
            .chain(question_tokens.iter())
            .map(|term| fold_diacritics(term))
            .collect();
        deduplicate(&mut query_terms);
        for term in &terms {
            if !query_terms.contains(term) {
                query_terms.push(term.clone());
            }
        }

        let alias_checks = Self::title_alias_checks(&terms, question_tokens, stats, title_counts);
        Self::apply_title_aliases(alias_checks, title_counts, &mut query_terms);
        self.repair_multiword_names(&query_terms, title_counts, stats, visited, snapshot_id)
            .await
    }

    async fn corpus_title_counts(
        &self,
        snapshot_id: &str,
    ) -> Result<std::collections::BTreeMap<String, (usize, usize)>, RetrievalError> {
        let titles = self
            .index
            .corpus_titles(snapshot_id.to_string())
            .await
            .map_err(|error| RetrievalError::Index(error.to_string()))?;
        Ok(titles
            .into_iter()
            .map(|title| {
                (
                    fold_diacritics(&title.title),
                    (title.document_frequency, title.document_count),
                )
            })
            .collect())
    }

    fn title_alias_checks(
        terms: &[String],
        question_tokens: &[String],
        stats: &HashMap<String, TermStatistics>,
        title_counts: &std::collections::BTreeMap<String, (usize, usize)>,
    ) -> Vec<(String, String)> {
        let mut alias_checks = Vec::new();
        let mut seen_terms = HashSet::new();
        for term in terms.iter().chain(question_tokens.iter()) {
            let folded = fold_diacritics(term);
            if seen_terms.insert(folded.clone())
                && stats
                    .get(&folded)
                    .is_none_or(|stat| stat.document_frequency == 0)
            {
                let mut candidate_titles: Vec<String> = title_counts
                    .keys()
                    .filter(|title| {
                        title.as_str() != folded.as_str()
                            && (phrase_tokens_match(title, &folded)
                                || is_contained_phrase(&folded, title))
                    })
                    .cloned()
                    .collect();
                candidate_titles.sort_by(|left, right| {
                    sentence_tokens(right)
                        .len()
                        .cmp(&sentence_tokens(left).len())
                        .then_with(|| left.cmp(right))
                });
                if let Some(title) = candidate_titles.into_iter().next() {
                    alias_checks.push((folded, title));
                }
            }
        }
        alias_checks
    }

    async fn repair_multiword_names(
        &self,
        query_terms: &[String],
        title_counts: &std::collections::BTreeMap<String, (usize, usize)>,
        stats: &HashMap<String, TermStatistics>,
        visited: &HashSet<String>,
        snapshot_id: &str,
    ) -> Result<Vec<String>, RetrievalError> {
        let mut repaired_terms = Vec::new();
        let max_checks = 24_usize;
        let mut checks = 0_usize;
        for term in query_terms {
            if !is_multiword_name(term) || checks >= max_checks {
                repaired_terms.push(term.clone());
                continue;
            }
            checks += 1;
            let mut candidates: Vec<_> = title_counts
                .iter()
                .filter(|(title, (df, _))| *df > 0 && is_contained_phrase(term, title))
                .collect();
            candidates.sort_by(|(left, _), (right, _)| {
                sentence_tokens(right)
                    .len()
                    .cmp(&sentence_tokens(left).len())
                    .then_with(|| left.cmp(right))
            });
            let mut replacement = term.clone();
            let has_body_match = stats
                .get(term)
                .is_some_and(|stat| stat.document_frequency > 0);
            let has_unseen = self.has_unseen_match(term, visited, snapshot_id).await?;
            if !has_body_match && !has_unseen {
                if let Some((candidate, _)) = candidates.first() {
                    replacement = (*candidate).clone();
                }
            } else if let Some((candidate, _)) = candidates.first()
                && candidate.as_str() != term.as_str()
            {
                let has_candidate_unseen = self
                    .has_unseen_match(candidate, visited, snapshot_id)
                    .await?;
                if has_candidate_unseen {
                    repaired_terms.push((*candidate).clone());
                }
            }
            repaired_terms.push(replacement);
        }
        deduplicate(&mut repaired_terms);
        Ok(repaired_terms)
    }

    /// 论文 Appendix D：仅当原词无语料命中而标题别名有命中时，按最长别名替换。
    fn apply_title_aliases(
        alias_checks: Vec<(String, String)>,
        title_counts: &std::collections::BTreeMap<String, (usize, usize)>,
        query_terms: &mut Vec<String>,
    ) {
        let mut alias_for: HashMap<String, String> = HashMap::new();
        for (original, alias) in alias_checks {
            let alias = fold_diacritics(&alias);
            if title_counts
                .get(&alias)
                .is_some_and(|(document_frequency, _)| *document_frequency > 0)
                && original != alias
            {
                let longer = alias_for.get(&original).is_none_or(|current| {
                    sentence_tokens(alias.as_str()).len() > sentence_tokens(current.as_str()).len()
                });
                if longer {
                    alias_for.insert(original, alias);
                }
            }
        }
        for term in query_terms.iter_mut() {
            if let Some(alias) = alias_for.get(term) {
                term.clone_from(alias);
            } else if !is_multiword_name(term) {
                for (original, alias) in &alias_for {
                    if sentence_tokens(original)
                        .iter()
                        .all(|token| sentence_tokens(term).contains(token))
                    {
                        term.clone_from(alias);
                        break;
                    }
                }
            }
        }
        deduplicate(query_terms);
    }

    fn rank_activated_terms(
        &self,
        seeds: &[ScoredCandidate],
        question_tokens: &[String],
        terms: &[String],
        stats: &HashMap<String, TermStatistics>,
        title_set: &HashSet<String>,
    ) -> Vec<ActivatedTerm> {
        let mut priority_by_term: HashMap<String, f64> = HashMap::new();
        let max_seed_score = seeds.iter().map(|seed| seed.score).fold(0.0_f64, f64::max);
        let question_set: HashSet<_> = question_tokens.iter().cloned().collect();
        let question_idfs: HashMap<_, _> = question_tokens
            .iter()
            .filter_map(|term| stats.get(term).map(|stat| (term.clone(), idf(stat))))
            .collect();

        for seed in seeds {
            let seed_weight = if max_seed_score > 0.0 {
                0.5 + 0.5 * seed.score / max_seed_score
            } else {
                0.5
            };
            let sentences = split_sentences(&seed.hit.content);
            for term in terms {
                let term_tokens = sentence_tokens(term);
                if term_tokens.is_empty()
                    || term_tokens.iter().all(|token| question_set.contains(token))
                {
                    continue;
                }
                let Some(stat) = stats.get(term) else {
                    continue;
                };
                if stat.document_frequency == 0 {
                    continue;
                }
                // 论文 Appendix D：标题别名按词独立匹配（M），tf 仍逐句统计连续短语。
                let tf: usize = sentences
                    .iter()
                    .map(|sentence| {
                        let tokens = sentence_tokens(sentence);
                        if title_set.contains(term)
                            && term_tokens.iter().any(|token| tokens.contains(token))
                        {
                            1
                        } else {
                            count_phrase(&tokens, &term_tokens)
                        }
                    })
                    .sum();
                if tf == 0 {
                    continue;
                }
                let connection = sentences
                    .iter()
                    .filter_map(|sentence| {
                        let tokens = sentence_tokens(sentence);
                        (term_tokens.iter().all(|token| tokens.contains(token))).then(|| {
                            question_set
                                .iter()
                                .filter(|token| tokens.contains(token))
                                .filter_map(|token| question_idfs.get(token))
                                .sum::<f64>()
                        })
                    })
                    .fold(0.0_f64, f64::max);
                let priority =
                    seed_weight * (1.0 + usize_as_f64(tf).ln()) * idf(stat) * (1.0 + connection);
                priority_by_term
                    .entry(term.clone())
                    .and_modify(|existing| *existing = existing.max(priority))
                    .or_insert(priority);
            }
        }

        let mut activated: Vec<_> = priority_by_term
            .into_iter()
            .map(|(term, priority)| ActivatedTerm { term, priority })
            .collect();
        activated.sort_by(|left, right| {
            right
                .priority
                .total_cmp(&left.priority)
                .then_with(|| left.term.cmp(&right.term))
        });
        activated.truncate(self.config.term_limit);
        activated
    }

    async fn has_unseen_match(
        &self,
        term: &str,
        visited: &HashSet<String>,
        snapshot_id: &str,
    ) -> Result<bool, RetrievalError> {
        let escaped = term.replace('"', "\"\"");
        let hits = self
            .index
            .search(SearchRequest {
                snapshot_id: snapshot_id.to_string(),
                match_expression: format!("\"{escaped}\""),
                weights: Bm25Weights::default(),
                limit: 1,
            })
            .await
            .map_err(|error| RetrievalError::Index(error.to_string()))?;
        Ok(hits.iter().any(|hit| !visited.contains(&hit.chunk_id)))
    }

    async fn retrieve_terms(
        &self,
        snapshot_id: &str,
        question: &str,
        terms: &[ActivatedTerm],
        visited: &HashSet<String>,
    ) -> Result<Vec<Vec<SearchHit>>, RetrievalError> {
        let mut query_terms: Vec<_> = terms.iter().map(|term| term.term.clone()).collect();
        query_terms.extend(sentence_tokens(question));
        deduplicate(&mut query_terms);
        let ranking_expression = match_expression(&query_terms);
        let mut lists = Vec::with_capacity(terms.len());
        for term in terms {
            let required_term = match_expression(std::slice::from_ref(&term.term));
            let request = SearchRequest {
                snapshot_id: snapshot_id.to_string(),
                match_expression: format!("({ranking_expression}) AND {required_term}"),
                weights: Bm25Weights::default(),
                // 先请求足够多的高排名结果，再过滤已访问项，避免 visited 项挤掉新证据。
                limit: self.config.per_term_limit.saturating_add(visited.len()),
            };
            let hits = self
                .index
                .search(request)
                .await
                .map_err(|error| RetrievalError::Index(error.to_string()))?;
            lists.push(
                hits.into_iter()
                    .filter(|hit| !visited.contains(&hit.chunk_id))
                    .take(self.config.per_term_limit)
                    .collect(),
            );
        }
        Ok(lists)
    }

    async fn score(
        &self,
        question: &str,
        context: Vec<DecisionContextPassage>,
        candidates: Vec<DecisionCandidate>,
        state: &mut RunState,
    ) -> Result<Vec<ScoredCandidate>, DecisionError> {
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        let remaining = self.config.judgment_budget.saturating_sub(state.judgments);
        if candidates.len() > remaining {
            return Err(DecisionError::BudgetExceeded);
        }
        let mut all_scores = Vec::with_capacity(candidates.len());
        for batch in candidates.chunks(self.config.model_batch_size) {
            let request = DecisionRequest {
                question: question.to_string(),
                context: context.clone(),
                candidates: batch.to_vec(),
            };
            // 先计入本次尝试；适配器内部可能按服务端上限拆分为多个 HTTP 请求，
            // 因此成功后补上额外的请求数（失败时这次尝试仍已发出）。
            state.model_requests = state.model_requests.saturating_add(1);
            let (scores, usage) = self.judge.judge(request).await?;
            state.model_requests = state
                .model_requests
                .saturating_add(usage.requests.saturating_sub(1));
            validate_scores(batch, &scores, usage.skipped_candidates)?;
            state.judgments = state.judgments.saturating_add(scores.len());
            state.merge_usage(usage);
            all_scores.extend(scores);
        }
        if state.judgments >= self.config.judgment_budget && all_scores.len() < candidates.len() {
            return Err(DecisionError::BudgetExceeded);
        }
        let scores = all_scores
            .into_iter()
            .filter_map(|score| {
                state
                    .hits
                    .get(&score.candidate_id)
                    .map(|hit| ScoredCandidate {
                        hit: hit.clone(),
                        score: score.probability,
                        first_rank: state
                            .first_rank
                            .get(&score.candidate_id)
                            .copied()
                            .unwrap_or(0),
                    })
            })
            .collect();
        state.rounds += 1;
        Ok(scores)
    }
}

fn final_scoring_pool(
    pool_ids: &[String],
    prior_ranking: &[ScoredCandidate],
    state: &RunState,
    final_incoming_limit: usize,
    context_limit: usize,
) -> (Vec<String>, Vec<(String, Option<f64>)>) {
    let new_ids: Vec<_> = pool_ids
        .iter()
        .filter(|id| !state.history.contains_key(*id))
        .take(final_incoming_limit)
        .cloned()
        .collect();
    let mut old_ids: Vec<_> = state.history.keys().cloned().collect();
    old_ids.sort_by(|left, right| state.compare_history(left, right));
    old_ids.truncate(pool_ids.len().saturating_sub(new_ids.len()));
    old_ids.extend(new_ids);
    deduplicate(&mut old_ids);
    let context = prior_ranking
        .iter()
        .take(context_limit)
        .map(|candidate| (candidate.hit.chunk_id.clone(), Some(candidate.score)))
        .collect();
    (old_ids, context)
}

fn decision_candidate(hit: &SearchHit) -> DecisionCandidate {
    DecisionCandidate {
        id: hit.chunk_id.clone(),
        source_url: hit.source_url.clone(),
        heading_path: hit.heading_path.clone(),
        content: hit.content.clone(),
    }
}

struct ActivatedTerm {
    term: String,
    priority: f64,
}

#[derive(Debug, Clone)]
struct ScoredCandidate {
    hit: SearchHit,
    score: f64,
    first_rank: usize,
}

struct RunState {
    hits: HashMap<String, SearchHit>,
    first_rank: HashMap<String, usize>,
    initial_ids: Vec<String>,
    protected: Vec<String>,
    accumulated_seeds: Vec<String>,
    expanded: HashSet<String>,
    visited: HashSet<String>,
    history: HashMap<String, f64>,
    ranking: Vec<ScoredCandidate>,
    next_rank: usize,
    rounds: usize,
    judgments: usize,
    model_requests: usize,
    usage: Option<DecisionUsage>,
    initial_bm25: Vec<SearchHit>,
    title_counts: Option<std::sync::Arc<std::collections::BTreeMap<String, (usize, usize)>>>,
}

impl RunState {
    fn new(initial: Vec<SearchHit>, protected_limit: usize) -> Self {
        let mut state = Self {
            hits: HashMap::new(),
            first_rank: HashMap::new(),
            initial_ids: Vec::with_capacity(initial.len()),
            protected: Vec::new(),
            accumulated_seeds: Vec::new(),
            expanded: HashSet::new(),
            visited: HashSet::new(),
            history: HashMap::new(),
            ranking: Vec::new(),
            next_rank: 0,
            rounds: 0,
            judgments: 0,
            model_requests: 0,
            usage: None,
            initial_bm25: initial.clone(),
            title_counts: None,
        };
        for hit in initial {
            state.remember(hit.clone());
            state.initial_ids.push(hit.chunk_id.clone());
            if state.protected.len() < protected_limit {
                state.protected.push(hit.chunk_id);
            }
        }
        state
    }

    fn remember(&mut self, hit: SearchHit) {
        if !self.first_rank.contains_key(&hit.chunk_id) {
            self.first_rank.insert(hit.chunk_id.clone(), self.next_rank);
            self.next_rank += 1;
        }
        self.hits.entry(hit.chunk_id.clone()).or_insert(hit);
    }

    fn update_ranking(&mut self, mut ranking: Vec<ScoredCandidate>) {
        ranking.sort_by(compare_candidates);
        for candidate in &ranking {
            self.visited.insert(candidate.hit.chunk_id.clone());
            self.history
                .insert(candidate.hit.chunk_id.clone(), candidate.score);
        }
        self.ranking = ranking;
    }

    fn next_seeds(&self, limit: usize) -> Vec<ScoredCandidate> {
        self.ranking
            .iter()
            .filter(|candidate| !self.expanded.contains(&candidate.hit.chunk_id))
            .take(limit)
            .cloned()
            .collect()
    }

    fn compare_history(&self, left: &str, right: &str) -> std::cmp::Ordering {
        self.history
            .get(right)
            .copied()
            .unwrap_or_default()
            .total_cmp(&self.history.get(left).copied().unwrap_or_default())
            .then_with(|| self.first_rank.get(left).cmp(&self.first_rank.get(right)))
    }

    fn merge_usage(&mut self, usage: DecisionUsage) {
        if let Some(existing) = &mut self.usage {
            existing.requests = existing.requests.saturating_add(usage.requests);
            if existing.model != usage.model {
                existing.model = format!("{},{}", existing.model, usage.model);
            }
            existing.input_tokens = add_optional(existing.input_tokens, usage.input_tokens);
            existing.output_tokens = add_optional(existing.output_tokens, usage.output_tokens);
        } else {
            self.usage = Some(usage);
        }
    }

    /// 后续扩展或 JEV 失败时保留已经完成的 JEV 排名，并明确标记结果不完整。
    fn partial_sag2(&self, message: &str) -> RetrievalExecution {
        let hits: Vec<_> = self
            .ranking
            .iter()
            .map(|candidate| candidate.hit.clone())
            .collect();
        RetrievalExecution {
            hits,
            mode: RetrievalMode::Sag2Jev,
            complete: false,
            rounds: self.rounds,
            judgments: self.judgments,
            model_requests: self.model_requests,
            message: Some(format!(
                "SAG2/JEV stopped before completing all rounds; returned partial JEV ranking: {message}"
            )),
            usage: self.usage.clone(),
        }
    }

    fn bm25_fallback(&self, message: &str) -> RetrievalExecution {
        RetrievalExecution {
            hits: self.initial_bm25.clone(),
            mode: RetrievalMode::Bm25,
            complete: false,
            rounds: self.rounds,
            judgments: self.judgments,
            model_requests: self.model_requests,
            message: Some(format!(
                "SAG2/JEV did not complete; returned BM25 evidence: {message}"
            )),
            usage: self.usage.clone(),
        }
    }
}

fn compare_candidates(left: &ScoredCandidate, right: &ScoredCandidate) -> std::cmp::Ordering {
    right
        .score
        .total_cmp(&left.score)
        .then_with(|| left.first_rank.cmp(&right.first_rank))
        .then_with(|| left.hit.chunk_id.cmp(&right.hit.chunk_id))
}

fn validate_scores(
    candidates: &[DecisionCandidate],
    scores: &[DecisionScore],
    skipped_candidates: usize,
) -> Result<(), DecisionError> {
    if candidates.len() != scores.len() + skipped_candidates {
        return Err(DecisionError::InvalidResponse(
            "score count does not match candidate count".to_string(),
        ));
    }
    let expected: HashSet<_> = candidates
        .iter()
        .map(|candidate| candidate.id.as_str())
        .collect();
    let mut actual = HashSet::new();
    for score in scores {
        if !score.probability.is_finite() || !(0.0..=1.0).contains(&score.probability) {
            return Err(DecisionError::InvalidResponse(
                "candidate probability must be finite and between 0 and 1".to_string(),
            ));
        }
        if !expected.contains(score.candidate_id.as_str()) || !actual.insert(&score.candidate_id) {
            return Err(DecisionError::InvalidResponse(
                "score IDs must match candidate IDs exactly once".to_string(),
            ));
        }
    }
    Ok(())
}

fn match_expression(terms: &[String]) -> String {
    terms
        .iter()
        .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" OR ")
}

fn interleave(lists: &[Vec<SearchHit>], limit: usize) -> Vec<SearchHit> {
    let max_len = lists.iter().map(Vec::len).max().unwrap_or(0);
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    for rank in 0..max_len {
        for list in lists {
            if let Some(hit) = list.get(rank)
                && seen.insert(hit.chunk_id.clone())
            {
                result.push(hit.clone());
                if result.len() >= limit {
                    return result;
                }
            }
        }
    }
    result
}

fn deduplicate<T: Eq + std::hash::Hash + Clone>(items: &mut Vec<T>) {
    let mut seen = HashSet::new();
    items.retain(|item| seen.insert(item.clone()));
}

fn usize_as_f64(value: usize) -> f64 {
    f64::from(u32::try_from(value).unwrap_or(u32::MAX))
}

fn idf(statistics: &TermStatistics) -> f64 {
    let documents = usize_as_f64(statistics.document_count);
    let frequency = usize_as_f64(statistics.document_frequency);
    ((documents - frequency + 0.5) / (frequency + 0.5) + 1.0).ln()
}

fn expansion_terms_in_sentence(text: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut name = Vec::new();
    for raw in text.split(|character: char| !character.is_alphanumeric()) {
        if raw.is_empty() {
            flush_name(&mut name, &mut terms);
            continue;
        }
        if raw.chars().next().is_some_and(char::is_uppercase) {
            name.push(raw.to_lowercase());
        } else {
            flush_name(&mut name, &mut terms);
            terms.extend(sentence_tokens(raw));
        }
    }
    flush_name(&mut name, &mut terms);
    deduplicate(&mut terms);
    terms
}

fn flush_name(name: &mut Vec<String>, terms: &mut Vec<String>) {
    if !name.is_empty() {
        if name.len() > 1 {
            terms.push(name.join(" "));
        } else {
            terms.push(name[0].clone());
        }
        name.clear();
    }
}

fn sentence_tokens(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    for raw in text.split(|character: char| !character.is_alphanumeric()) {
        if raw.is_empty() {
            continue;
        }
        let cjk: Vec<_> = raw.chars().collect();
        if cjk.iter().all(|character| is_cjk(*character)) && cjk.len() > 1 {
            tokens.extend(cjk.windows(2).map(|pair| pair.iter().collect()));
            continue;
        }
        tokens.extend(
            split_camel_case(raw)
                .into_iter()
                .map(|part| part.to_lowercase()),
        );
    }
    tokens
}

fn fold_diacritics(text: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    text.to_lowercase()
        .nfd()
        .filter(|character| !is_combining_mark(*character))
        .collect()
}

fn is_combining_mark(character: char) -> bool {
    unicode_normalization::char::is_combining_mark(character)
}

fn phrase_tokens_match(title: &str, term: &str) -> bool {
    let title_tokens = sentence_tokens(title);
    let term_tokens = sentence_tokens(term);
    let folded_title: Vec<_> = title_tokens
        .iter()
        .map(|token| fold_diacritics(token))
        .collect();
    let folded_term: Vec<_> = term_tokens
        .iter()
        .map(|token| fold_diacritics(token))
        .collect();
    !folded_title.is_empty()
        && !folded_term.is_empty()
        && folded_title != folded_term
        && folded_title
            .windows(folded_term.len())
            .any(|window| window == folded_term)
}

fn is_multiword_name(term: &str) -> bool {
    term.split_whitespace().count() > 1
}

fn is_contained_phrase(term: &str, title: &str) -> bool {
    phrase_tokens_match(title, term)
}

fn count_phrase(tokens: &[String], phrase: &[String]) -> usize {
    if phrase.is_empty() || phrase.len() > tokens.len() {
        return 0;
    }
    tokens
        .windows(phrase.len())
        .filter(|window| *window == phrase)
        .count()
}

fn add_optional(left: Option<u64>, right: Option<u64>) -> Option<u64> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.saturating_add(right)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::sync::Mutex;
    use std::task::{Context, Poll, Waker};

    use sag2agent_core::error::StoreError;
    use sag2agent_core::ports::retrieval::{
        BoxFuture, CorpusTitle, DecisionRequest, TermStatistics,
    };

    use super::*;

    struct FakeIndex {
        initial: Vec<SearchHit>,
        expansions: HashMap<String, Vec<SearchHit>>,
        statistics: Vec<TermStatistics>,
        titles: Vec<CorpusTitle>,
        queries: Mutex<Vec<String>>,
    }

    impl AsyncSearchIndex for FakeIndex {
        fn search(
            &self,
            request: SearchRequest,
        ) -> BoxFuture<'_, Result<Vec<SearchHit>, StoreError>> {
            Box::pin(async move {
                self.queries
                    .lock()
                    .unwrap()
                    .push(request.match_expression.clone());
                let terms: Vec<String> = if let Some((_, required_term)) =
                    request.match_expression.rsplit_once(") AND ")
                {
                    vec![required_term.trim().trim_matches('"').to_string()]
                } else {
                    request
                        .match_expression
                        .split(" OR ")
                        .map(|term| term.trim_matches('"').to_string())
                        .collect()
                };
                let mut hits = Vec::new();
                for term in &terms {
                    if term == "alpha" {
                        hits.extend(self.initial.clone());
                    }
                    if let Some(expansions) = self.expansions.get(term) {
                        hits.extend(expansions.clone());
                    }
                }
                let mut seen = HashSet::new();
                hits.retain(|hit| seen.insert(hit.chunk_id.clone()));
                hits.truncate(request.limit);
                Ok(hits)
            })
        }

        fn term_statistics(
            &self,
            _snapshot_id: String,
            terms: Vec<String>,
        ) -> BoxFuture<'_, Result<Vec<TermStatistics>, StoreError>> {
            Box::pin(async move {
                Ok(terms
                    .into_iter()
                    .filter_map(|term| {
                        self.statistics
                            .iter()
                            .find(|statistics| statistics.term == term)
                            .cloned()
                    })
                    .collect())
            })
        }

        fn corpus_titles(
            &self,
            _snapshot_id: String,
        ) -> BoxFuture<'_, Result<Vec<CorpusTitle>, StoreError>> {
            Box::pin(async move { Ok(self.titles.clone()) })
        }
    }

    #[derive(Default)]
    pub(crate) struct FakeJudge {
        requests: Mutex<Vec<DecisionRequest>>,
        invalid_score: bool,
    }

    impl EvidenceJudge for FakeJudge {
        fn judge(
            &self,
            request: DecisionRequest,
        ) -> BoxFuture<'_, Result<(Vec<DecisionScore>, DecisionUsage), DecisionError>> {
            Box::pin(async move {
                let scores = request
                    .candidates
                    .iter()
                    .map(|candidate| DecisionScore {
                        candidate_id: candidate.id.clone(),
                        probability: if self.invalid_score {
                            1.2
                        } else if candidate.content.contains("TARGET") {
                            0.99
                        } else if candidate.content.contains("ROOT") {
                            0.9
                        } else if candidate.content.contains("BRIDGE") {
                            0.8
                        } else {
                            0.1
                        },
                    })
                    .collect();
                self.requests.lock().unwrap().push(request);
                Ok((
                    scores,
                    DecisionUsage {
                        model: "test-jev".to_string(),
                        requests: 1,
                        input_tokens: Some(10),
                        output_tokens: Some(2),
                        skipped_candidates: 0,
                    },
                ))
            })
        }
    }

    pub(crate) fn hit(id: &str, content: &str, score: f64) -> SearchHit {
        SearchHit {
            chunk_id: id.to_string(),
            document_id: format!("doc_{id}"),
            snapshot_id: "snap_1".to_string(),
            heading_path: "Guide > Retrieval".to_string(),
            section_title: "Retrieval".to_string(),
            source_url: format!("https://docs.example/{id}"),
            content: content.to_string(),
            score,
        }
    }

    fn fixture() -> (FakeIndex, Vec<SearchHit>) {
        let root = hit("root", "ROOT bridgeword leads away from alpha.", 2.0);
        let bridge = hit("bridge", "BRIDGE targetword is the second hop.", 1.0);
        let target = hit("target", "TARGET supplies the answer.", 0.5);
        let index = FakeIndex {
            initial: vec![root.clone()],
            expansions: HashMap::from([
                ("bridgeword".to_string(), vec![bridge]),
                ("targetword".to_string(), vec![target]),
            ]),
            statistics: ["alpha", "bridgeword", "targetword"]
                .into_iter()
                .map(|term| TermStatistics {
                    term: term.to_string(),
                    document_frequency: 1,
                    document_count: 3,
                })
                .collect(),
            queries: Mutex::new(Vec::new()),
            titles: Vec::new(),
        };
        (index, vec![root])
    }

    pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        let mut future = std::pin::pin!(future);
        loop {
            if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
                return output;
            }
            std::thread::yield_now();
        }
    }

    #[test]
    fn follows_two_bridge_hops_and_finally_reranks_history() {
        let (index, _) = fixture();
        let judge = FakeJudge {
            requests: Mutex::new(Vec::new()),
            invalid_score: false,
        };
        let retrieval = Sag2Retriever::new(&index, &judge, Sag2Config::default());
        let execution = block_on(retrieval.retrieve("snap_1", "alpha")).unwrap();

        assert_eq!(execution.mode, RetrievalMode::Sag2Jev);
        assert!(execution.complete);
        assert_eq!(execution.rounds, 3);
        assert_eq!(execution.judgments, 6);
        assert_eq!(execution.model_requests, 3);
        assert_eq!(execution.hits[0].chunk_id, "target");
        assert_eq!(execution.usage.unwrap().model, "test-jev");
        let search_queries = index.queries.lock().unwrap();
        assert!(search_queries[0].contains("alpha"));
        for term in ["bridgeword", "targetword"] {
            let matching_queries: Vec<_> = search_queries
                .iter()
                .filter(|query| query.contains(term))
                .collect();
            assert_eq!(matching_queries.len(), 1, "one list per active term");
            assert!(
                matching_queries.iter().all(|query| query.contains("alpha")),
                "each expansion list must retain the original question terms"
            );
        }
        let requests = judge.requests.lock().unwrap();
        assert!(
            requests[0].context.is_empty(),
            "initial judgment must not have retrieved context"
        );
        assert!(
            requests[1]
                .context
                .iter()
                .any(|passage| passage.id == "root")
        );
        assert!(
            requests[1].context.iter().any(|context| requests[1]
                .candidates
                .iter()
                .any(|candidate| candidate.id == context.id)),
            "expansion context intentionally overlaps the scoring candidate set"
        );
        assert!(
            requests[2]
                .context
                .iter()
                .any(|passage| passage.prior_score.is_some())
        );
    }

    #[test]
    fn invalid_model_scores_fall_back_to_truthfully_labeled_bm25() {
        let (index, initial) = fixture();
        let judge = FakeJudge {
            requests: Mutex::new(Vec::new()),
            invalid_score: true,
        };
        let retrieval = Sag2Retriever::new(&index, &judge, Sag2Config::default());
        let execution = block_on(retrieval.retrieve("snap_1", "alpha")).unwrap();

        assert_eq!(execution.mode, RetrievalMode::Bm25);
        assert!(!execution.complete);
        assert_eq!(execution.hits, initial);
        assert!(execution.message.unwrap().contains("probability"));
        assert_eq!(execution.model_requests, 1);
        assert_eq!(execution.judgments, 0);
    }

    #[test]
    fn judgment_budget_is_not_silently_exceeded_or_truncated() {
        let (index, initial) = fixture();
        let judge = FakeJudge {
            requests: Mutex::new(Vec::new()),
            invalid_score: false,
        };
        let retrieval = Sag2Retriever::new(
            &index,
            &judge,
            Sag2Config {
                judgment_budget: 1,
                ..Sag2Config::default()
            },
        );
        let execution = block_on(retrieval.retrieve("snap_1", "alpha")).unwrap();

        assert_eq!(execution.mode, RetrievalMode::Sag2Jev);
        assert!(!execution.complete);
        assert_eq!(execution.hits.len(), 1);
        assert_eq!(execution.hits[0].chunk_id, "root");
        assert!(execution.message.unwrap().contains("budget exhausted"));
        assert_eq!(execution.rounds, 1);
        assert_eq!(execution.judgments, 1);
        assert_eq!(execution.model_requests, 1);
        let _ = initial;
    }

    #[test]
    fn later_round_failure_keeps_partial_jev_ranking_and_marks_incomplete() {
        struct FailsAfterFirstRound {
            calls: Mutex<usize>,
        }
        impl EvidenceJudge for FailsAfterFirstRound {
            fn judge(
                &self,
                request: DecisionRequest,
            ) -> BoxFuture<'_, Result<(Vec<DecisionScore>, DecisionUsage), DecisionError>>
            {
                Box::pin(async move {
                    let mut calls = self.calls.lock().unwrap();
                    *calls += 1;
                    if *calls > 1 {
                        return Err(DecisionError::Unavailable("simulated outage".to_string()));
                    }
                    Ok((
                        request
                            .candidates
                            .iter()
                            .map(|candidate| DecisionScore {
                                candidate_id: candidate.id.clone(),
                                probability: if candidate.content.contains("ROOT") {
                                    0.9
                                } else {
                                    0.1
                                },
                            })
                            .collect(),
                        DecisionUsage {
                            model: "test-jev".to_string(),
                            requests: 1,
                            input_tokens: Some(10),
                            output_tokens: Some(2),
                            skipped_candidates: 0,
                        },
                    ))
                })
            }
        }
        let (index, _) = fixture();
        let judge = FailsAfterFirstRound {
            calls: Mutex::new(0),
        };
        let retrieval = Sag2Retriever::new(&index, &judge, Sag2Config::default());
        let execution = block_on(retrieval.retrieve("snap_1", "alpha")).unwrap();

        assert_eq!(execution.mode, RetrievalMode::Sag2Jev);
        assert!(!execution.complete);
        assert_eq!(execution.rounds, 1);
        assert_eq!(execution.hits[0].chunk_id, "root");
        assert!(execution.message.unwrap().contains("partial"));
    }

    #[test]
    fn expansion_lists_are_term_constrained_and_keep_question_terms() {
        let (mut index, _) = fixture();
        index.expansions.insert(
            "contextword".to_string(),
            vec![hit("context", "contextword is a distinct passage.", 0.25)],
        );
        let judge = FakeJudge {
            requests: Mutex::new(Vec::new()),
            invalid_score: false,
        };
        let retrieval = Sag2Retriever::new(&index, &judge, Sag2Config::default());
        let terms = vec![
            ActivatedTerm {
                term: "bridgeword".to_string(),
                priority: 2.0,
            },
            ActivatedTerm {
                term: "contextword".to_string(),
                priority: 1.0,
            },
        ];

        let lists =
            block_on(retrieval.retrieve_terms("snap_1", "alpha", &terms, &HashSet::new())).unwrap();

        assert_eq!(lists.len(), 2);
        assert_eq!(
            lists[0]
                .iter()
                .map(|hit| hit.chunk_id.as_str())
                .collect::<Vec<_>>(),
            ["bridge"]
        );
        assert_eq!(
            lists[1]
                .iter()
                .map(|hit| hit.chunk_id.as_str())
                .collect::<Vec<_>>(),
            ["context"]
        );
        let queries = index.queries.lock().unwrap();
        assert_eq!(queries.len(), 2);
        assert_ne!(queries[0], queries[1]);
        assert!(queries[0].ends_with("AND \"bridgeword\""));
        assert!(queries[1].ends_with("AND \"contextword\""));
        assert!(queries[0].contains("alpha"));
        assert!(queries[1].contains("alpha"));
    }

    #[test]
    fn paper_question_query_keeps_up_to_eighty_distinct_terms() {
        let question = (0..100)
            .map(|index| format!("term{index}"))
            .collect::<Vec<_>>()
            .join(" ");
        let terms = query_terms(&question, MAX_INITIAL_QUERY_TERMS);
        assert_eq!(terms.len(), MAX_INITIAL_QUERY_TERMS);
        assert_eq!(terms.last().map(String::as_str), Some("term79"));
    }

    #[test]
    fn title_alias_repairs_accented_and_unmatched_terms_only() {
        let titles = std::collections::BTreeMap::from([("cafe runtime".to_string(), (2, 3))]);
        let mut query_terms = vec!["cafe".to_string(), "bridgeword".to_string()];

        Sag2Retriever::apply_title_aliases(
            vec![("cafe".to_string(), "café runtime".to_string())],
            &titles,
            &mut query_terms,
        );

        assert_eq!(query_terms, vec!["cafe runtime", "bridgeword"]);
    }

    #[test]
    fn unmatched_multiword_name_replaced_by_longest_corpus_title_subphrase() {
        let mut index = fixture().0;
        index.statistics = vec![
            TermStatistics {
                term: "alpha".to_string(),
                document_frequency: 1,
                document_count: 3,
            },
            TermStatistics {
                term: "bridgeword".to_string(),
                document_frequency: 1,
                document_count: 3,
            },
            TermStatistics {
                term: "async runtime task scheduling".to_string(),
                document_frequency: 1,
                document_count: 3,
            },
        ];
        index.titles = vec![
            CorpusTitle {
                title: "async runtime".to_string(),
                document_frequency: 1,
                document_count: 3,
            },
            CorpusTitle {
                title: "async runtime task scheduling".to_string(),
                document_frequency: 1,
                document_count: 3,
            },
        ];
        index.expansions.insert(
            "async runtime task scheduling".to_string(),
            vec![hit("longest", "TARGET longest bridgeword.", 0.1)],
        );
        index.expansions.insert(
            "async runtime".to_string(),
            vec![hit("shorter", "TARGET shorter bridgeword.", 0.1)],
        );
        let judge = FakeJudge {
            requests: Mutex::new(Vec::new()),
            invalid_score: false,
        };
        let retrieval = Sag2Retriever::new(&index, &judge, Sag2Config::default());

        let terms = block_on(retrieval.repair_expansion_terms(
            "snap_1",
            vec!["async runtime".to_string(), "bridgeword".to_string()],
            &["alpha".to_string()],
            &mut HashMap::from([
                (
                    "async runtime".to_string(),
                    TermStatistics {
                        term: "async runtime".to_string(),
                        document_frequency: 0,
                        document_count: 3,
                    },
                ),
                (
                    "bridgeword".to_string(),
                    TermStatistics {
                        term: "bridgeword".to_string(),
                        document_frequency: 1,
                        document_count: 3,
                    },
                ),
            ]),
            &HashSet::new(),
            None,
        ))
        .unwrap();

        assert!(
            terms
                .iter()
                .any(|term| term == "async runtime task scheduling"),
            "longest contained title must be selected: {terms:?}"
        );
    }

    #[test]
    fn term_frequency_does_not_cross_sentence_boundaries() {
        let seed = ScoredCandidate {
            score: 1.0,
            first_rank: 0,
            hit: hit("seed", "ROOT bridgeword. bridgeword again. alpha.", 1.0),
        };
        let (index, _) = fixture();
        let judge = FakeJudge::default();
        let retrieval = Sag2Retriever::new(&index, &judge, Sag2Config::default());
        let stats = HashMap::from([
            (
                "bridgeword bridgeword".to_string(),
                TermStatistics {
                    term: "bridgeword bridgeword".to_string(),
                    document_frequency: 1,
                    document_count: 3,
                },
            ),
            (
                "bridgeword".to_string(),
                TermStatistics {
                    term: "bridgeword".to_string(),
                    document_frequency: 1,
                    document_count: 3,
                },
            ),
        ]);
        let activated = retrieval.rank_activated_terms(
            &[seed],
            &["alpha".to_string()],
            &[
                "bridgeword bridgeword".to_string(),
                "bridgeword".to_string(),
            ],
            &stats,
            &HashSet::new(),
        );

        assert_eq!(activated.len(), 1);
        assert_eq!(activated[0].term, "bridgeword");
    }
}

#[cfg(test)]
mod appendix_d_regressions {
    use std::sync::Mutex;

    use sag2agent_core::error::StoreError;
    use sag2agent_core::ports::retrieval::{BoxFuture, CorpusTitle};

    use super::*;
    use crate::sag2::tests::{FakeJudge, block_on, hit};

    fn exact_index(documents: Vec<(&str, Vec<&str>)>) -> Vec<(String, Vec<Vec<String>>)> {
        documents
            .into_iter()
            .map(|(chunk_id, sentences)| {
                (
                    chunk_id.to_string(),
                    sentences
                        .iter()
                        .map(|sentence| sentence_tokens(sentence))
                        .collect(),
                )
            })
            .collect()
    }

    struct StubIndex {
        documents: Vec<(String, Vec<Vec<String>>)>,
        titles: Vec<CorpusTitle>,
        queries: Mutex<Vec<String>>,
    }

    impl StubIndex {
        fn new(documents: Vec<(&str, Vec<&str>)>, titles: Vec<CorpusTitle>) -> Self {
            Self {
                documents: exact_index(documents),
                titles,
                queries: Mutex::new(Vec::new()),
            }
        }

        fn term_stats(&self, term: &str) -> TermStatistics {
            let tokens = sentence_tokens(term);
            let document_frequency = self
                .documents
                .iter()
                .filter(|(_, sentences)| {
                    sentences
                        .iter()
                        .any(|sentence| count_phrase(sentence, &tokens) > 0)
                })
                .count();
            let doc_count = self.documents.len();
            TermStatistics {
                term: term.to_string(),
                document_frequency,
                document_count: doc_count,
            }
        }
    }

    impl AsyncSearchIndex for StubIndex {
        fn search(
            &self,
            request: SearchRequest,
        ) -> BoxFuture<'_, Result<Vec<SearchHit>, StoreError>> {
            Box::pin(async move {
                self.queries
                    .lock()
                    .unwrap()
                    .push(request.match_expression.clone());
                let terms: Vec<_> = request
                    .match_expression
                    .split(" OR ")
                    .map(|term| term.trim_matches('"'))
                    .collect();
                let mut hits = Vec::new();
                for (chunk_id, sentences) in &self.documents {
                    let count = terms
                        .iter()
                        .map(|term| {
                            let tokens = sentence_tokens(term);
                            sentences
                                .iter()
                                .map(|sentence| count_phrase(sentence, &tokens))
                                .sum::<usize>()
                        })
                        .sum::<usize>();
                    if count > 0 {
                        hits.push(SearchHit {
                            chunk_id: chunk_id.clone(),
                            document_id: format!("doc_{chunk_id}"),
                            snapshot_id: "snap_1".to_string(),
                            heading_path: "Guide > Retrieval".to_string(),
                            section_title: "Retrieval".to_string(),
                            source_url: format!("https://docs.example/{chunk_id}"),
                            score: usize_as_f64(count),
                            content: sentences
                                .iter()
                                .map(|sentence| sentence.join(" "))
                                .collect::<Vec<_>>()
                                .join(". "),
                        });
                    }
                }
                Ok(hits)
            })
        }

        fn term_statistics(
            &self,
            _snapshot_id: String,
            terms: Vec<String>,
        ) -> BoxFuture<'_, Result<Vec<TermStatistics>, StoreError>> {
            Box::pin(async move { Ok(terms.iter().map(|term| self.term_stats(term)).collect()) })
        }

        fn corpus_titles(
            &self,
            _snapshot_id: String,
        ) -> BoxFuture<'_, Result<Vec<CorpusTitle>, StoreError>> {
            Box::pin(async move { Ok(self.titles.clone()) })
        }
    }

    #[test]
    fn title_alias_repairs_unmatched_diacritic_name_and_skips_matched_term() {
        let index = StubIndex::new(
            vec![("doc1", vec!["Café runtime supports alpha bridgeword"])],
            vec![CorpusTitle {
                title: "Café Runtime".to_string(),
                document_frequency: 1,
                document_count: 1,
            }],
        );
        let judge = FakeJudge::default();
        let retrieval = Sag2Retriever::new(&index, &judge, Sag2Config::default());
        let seeds = vec![ScoredCandidate {
            score: 1.0,
            first_rank: 0,
            hit: hit("seed", "Cafe Runtime plain alpha bridgeword", 1.0),
        }];
        let activated =
            block_on(retrieval.expansion_terms("snap_1", "alpha", &seeds, &HashSet::new()))
                .unwrap();
        let terms: Vec<_> = activated.iter().map(|term| term.term.as_str()).collect();
        assert!(
            terms.contains(&"cafe runtime"),
            "accented title alias must repair unmatched Cafe Runtime: {terms:?}"
        );
        assert!(
            terms.contains(&"bridgeword"),
            "normal terms must remain: {terms:?}"
        );
    }

    #[test]
    fn longest_contained_corpus_title_replaces_unmatched_multiword_expansion() {
        let index = StubIndex::new(
            vec![(
                "doc1",
                vec!["docs.rs graceful shutdown guide alpha bridgeword"],
            )],
            vec![
                CorpusTitle {
                    title: "Graceful Shutdown".to_string(),
                    document_frequency: 1,
                    document_count: 1,
                },
                CorpusTitle {
                    title: "Graceful Shutdown Guide".to_string(),
                    document_frequency: 1,
                    document_count: 1,
                },
            ],
        );
        let judge = FakeJudge::default();
        let retrieval = Sag2Retriever::new(&index, &judge, Sag2Config::default());
        let seeds = vec![ScoredCandidate {
            score: 1.0,
            first_rank: 0,
            hit: hit("seed", "Graceful Shutdown alpha bridgeword", 1.0),
        }];
        let activated =
            block_on(retrieval.expansion_terms("snap_1", "alpha", &seeds, &HashSet::new()))
                .unwrap();
        let terms: Vec<_> = activated.iter().map(|term| term.term.as_str()).collect();
        assert!(
            terms.contains(&"graceful shutdown guide"),
            "longest contained title must win: {terms:?}"
        );
    }

    #[test]
    fn term_frequency_never_spans_sentence_boundaries() {
        let index = StubIndex::new(
            vec![("doc1", vec!["alpha beta", "gamma delta"])],
            Vec::new(),
        );
        let judge = FakeJudge::default();
        let retrieval = Sag2Retriever::new(&index, &judge, Sag2Config::default());
        let seeds = vec![ScoredCandidate {
            score: 1.0,
            first_rank: 0,
            hit: hit("seed", "alpha beta. gamma delta", 1.0),
        }];
        let stats = HashMap::from([
            (
                "beta gamma".to_string(),
                TermStatistics {
                    term: "beta gamma".to_string(),
                    document_frequency: 0,
                    document_count: 1,
                },
            ),
            (
                "alpha".to_string(),
                TermStatistics {
                    term: "alpha".to_string(),
                    document_frequency: 1,
                    document_count: 1,
                },
            ),
        ]);
        let activated = retrieval.rank_activated_terms(
            &seeds,
            &["alpha".to_string()],
            &["beta gamma".to_string(), "alpha".to_string()],
            &stats,
            &HashSet::new(),
        );
        assert!(
            !activated.iter().any(|term| term.term == "beta gamma"),
            "phrases must not be counted across sentence boundaries"
        );
    }

    #[test]
    fn environment_overrides_sag2_budgets_and_ignores_invalid_values() {
        let values = std::collections::BTreeMap::from([
            ("SAG2AGENT_SAG2_JUDGMENT_BUDGET", "24"),
            ("SAG2AGENT_SAG2_CANDIDATE_LIMIT", "8"),
            ("SAG2AGENT_SAG2_EXPANSION_ROUNDS", "0"),
            ("SAG2AGENT_SAG2_SEED_LIMIT", "not-a-number"),
        ]);
        let config = Sag2Config::from_lookup(|name| values.get(name).map(|v| (*v).to_string()));
        assert_eq!(config.judgment_budget, 24);
        assert_eq!(config.candidate_limit, 8);
        assert_eq!(config.expansion_rounds, 0);
        assert_eq!(config.seed_limit, Sag2Config::default().seed_limit);
        assert_eq!(config.term_limit, Sag2Config::default().term_limit);
    }
}
