//! Unified AI streaming evaluation, `#vs` multi-model arena, S3 media upload, and state persistence.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{
    StreamExt,
    future::{join_all, try_join_all},
};
use rb_core::media::uuid_v7;
use rb_core::time::now_unix_secs;
use rb_core::{
    DomainError, ErrorKind, ImageFile, ImageOptions, MAX_HISTORY_TEXT_BYTES, Message, Part, Reply,
    Result, Role, SessionKey, Target, TurnEvent, Usage,
};
use smallvec::smallvec;
use tracing::Instrument as _;

use crate::engine::plan::{
    ContenderOutput, ExecutionPlan, StandardPlan, aggregate_versus_usage, build_judge_prompt,
    extract_image_options, format_contender_label, format_versus_result, validate_target,
};
use crate::infra::{GenerateRequest, ProviderEvent, Runtime};
use crate::skills::PostProcessor;

const CONTEXT_TTL_SECS: i64 = 2 * 3600;
const USAGE_TTL_SECS: i64 = 30 * 86400;

struct AbortHandlesOnDrop<T>(VecDeque<tokio::task::JoinHandle<T>>);

impl<T> AbortHandlesOnDrop<T> {
    const fn new() -> Self {
        Self(VecDeque::new())
    }

    fn push(&mut self, handle: tokio::task::JoinHandle<T>) {
        self.0.push_back(handle);
    }

    async fn next_result(&mut self) -> Option<std::result::Result<T, tokio::task::JoinError>> {
        let res = self.0.front_mut()?.await;
        let _ = self.0.pop_front();
        Some(res)
    }

    fn len(&self) -> usize {
        self.0.len()
    }
}

impl<T> Drop for AbortHandlesOnDrop<T> {
    fn drop(&mut self) {
        for handle in &self.0 {
            handle.abort();
        }
    }
}

pub(crate) async fn stream_ai_plan(
    rt: Arc<Runtime>,
    plan: ExecutionPlan,
    tx: tokio::sync::mpsc::Sender<Result<TurnEvent>>,
) -> bool {
    let target_spec = plan.target().raw_spec();
    let is_opencode = matches!(plan, ExecutionPlan::OpenCode(_));
    let is_versus = matches!(&plan, ExecutionPlan::Standard(s) if !s.versus.is_empty());
    let span = tracing::info_span!(
        "ai.generate",
        target = %target_spec,
        opencode = is_opencode,
        versus = is_versus,
    );
    stream_ai_plan_inner(rt, plan, tx).instrument(span).await
}

struct SingleTargetInput<'a> {
    qq: &'a str,
    group: &'a str,
    locale: rb_core::i18n::Locale,
    target: &'a Target,
    instructions: &'a [String],
    messages: &'a [Message],
    turn_messages: &'a [Message],
    image_opts: Option<&'a ImageOptions>,
    jev_rule_yaml: Option<&'a str>,
    raw_msg: &'a str,
    raw_ref: &'a str,
    skip_context: bool,
    explicit_len: Option<u8>,
    post_process: Option<PostProcessor>,
}

async fn stream_ai_plan_inner(
    rt: Arc<Runtime>,
    plan: ExecutionPlan,
    tx: tokio::sync::mpsc::Sender<Result<TurnEvent>>,
) -> bool {
    match plan {
        ExecutionPlan::OpenCode(oc) => {
            stream_single_target(
                &rt,
                SingleTargetInput {
                    qq: &oc.qq,
                    group: &oc.group,
                    locale: oc.locale,
                    target: &oc.target,
                    instructions: &[],
                    messages: &[],
                    turn_messages: &[],
                    image_opts: None,
                    jev_rule_yaml: None,
                    raw_msg: &oc.raw_msg,
                    raw_ref: &oc.raw_ref,
                    skip_context: true,
                    explicit_len: None,
                    post_process: None,
                },
                &tx,
            )
            .await
        }
        ExecutionPlan::Standard(sp) => {
            let sp = *sp;
            let loc = sp.locale;
            if !sp.versus.is_empty() {
                return match evaluate_versus_and_persist(&rt, sp).await {
                    Ok(reply) => {
                        match &reply {
                            Reply::Text { text, .. } => {
                                if !text.is_empty()
                                    && tx
                                        .send(Ok(TurnEvent::Delta(text.clone().into_owned())))
                                        .await
                                        .is_err()
                                {
                                    return false;
                                }
                            }
                            Reply::Images { urls, text } => {
                                if !text.is_empty()
                                    && tx.send(Ok(TurnEvent::Delta(text.clone()))).await.is_err()
                                {
                                    return false;
                                }
                                for url in urls {
                                    if tx
                                        .send(Ok(TurnEvent::ImageUploaded(url.clone())))
                                        .await
                                        .is_err()
                                    {
                                        return false;
                                    }
                                }
                            }
                            Reply::Json(val) => {
                                if tx
                                    .send(Ok(TurnEvent::Delta(val.to_string())))
                                    .await
                                    .is_err()
                                {
                                    return false;
                                }
                            }
                        }
                        let _ = tx.send(Ok(TurnEvent::Done(reply))).await;
                        true
                    }
                    Err(err) => {
                        let _ = tx.send(Err(err.with_locale(loc))).await;
                        false
                    }
                };
            }

            stream_single_target(
                &rt,
                SingleTargetInput {
                    qq: &sp.qq,
                    group: &sp.group,
                    locale: loc,
                    target: &sp.target,
                    instructions: &sp.instructions,
                    messages: &sp.all_messages,
                    turn_messages: &sp.turn_messages,
                    image_opts: sp.image_opts.as_ref(),
                    jev_rule_yaml: sp.jev_rule_yaml.as_deref(),
                    raw_msg: &sp.raw_msg,
                    raw_ref: &sp.raw_ref,
                    skip_context: sp.skip_context,
                    explicit_len: sp.explicit_len,
                    post_process: sp.post_process,
                },
                &tx,
            )
            .await
        }
    }
}

async fn stream_single_target(
    rt: &Arc<Runtime>,
    input: SingleTargetInput<'_>,
    tx: &tokio::sync::mpsc::Sender<Result<TurnEvent>>,
) -> bool {
    let loc = input.locale;
    let has_post_process = input.post_process.is_some();

    let mut prov_stream = match rt
        .providers
        .generate_stream(GenerateRequest {
            target: input.target,
            instructions: input.instructions,
            messages: input.messages,
            image_opts: input.image_opts,
            jev_rule_yaml: input.jev_rule_yaml,
            raw_msg: input.raw_msg,
            raw_ref: input.raw_ref,
            user_id: input.qq,
        })
        .await
    {
        Ok(s) => s,
        Err(err) => {
            let _ = tx.send(Err(err.with_locale(loc))).await;
            return false;
        }
    };

    let mut text = String::new();
    let mut upload_handles = AbortHandlesOnDrop::new();
    let mut usage = Usage::default();
    let mut model_id = input.target.raw_spec().to_string();

    while let Some(ev) = prov_stream.next().await {
        match ev {
            Ok(ProviderEvent::Delta(chunk)) => {
                text.push_str(&chunk);
                if !has_post_process && tx.send(Ok(TurnEvent::Delta(chunk))).await.is_err() {
                    return false;
                }
            }
            Ok(ProviderEvent::Image(img)) => {
                upload_handles.push(tokio::spawn(upload_single_image(Arc::clone(rt), img)));
            }
            Ok(ProviderEvent::Usage(u)) => {
                usage.input_tokens = usage.input_tokens.max(u.input_tokens);
                usage.output_tokens = usage.output_tokens.max(u.output_tokens);
                usage.reasoning_tokens = usage.reasoning_tokens.max(u.reasoning_tokens);
                usage.total_tokens = usage.total_tokens.max(u.total_tokens);
                if let Some(cost) = u.cost {
                    usage.cost = Some(usage.cost.map_or(cost, |cur| cur.max(cost)));
                }
            }
            Ok(ProviderEvent::ModelId(m)) if !m.is_empty() => {
                model_id = m;
            }
            Ok(ProviderEvent::ModelId(_)) => {}
            Err(err) => {
                let _ = tx.send(Err(err.with_locale(loc))).await;
                return false;
            }
        }
    }

    if let Some(pp) = input.post_process {
        let raw_text = std::mem::take(&mut text);
        match tokio::task::spawn_blocking(move || pp(raw_text)).await {
            Ok(processed) => {
                text = processed;
            }
            Err(join_err) => {
                let _ = tx
                    .send(Err(DomainError::internal(format!(
                        "post-process task failed: {join_err}"
                    ))
                    .with_locale(loc)))
                    .await;
                return false;
            }
        }
        if !text.is_empty() && tx.send(Ok(TurnEvent::Delta(text.clone()))).await.is_err() {
            return false;
        }
    }

    let mut urls = Vec::with_capacity(upload_handles.len());
    while let Some(join_res) = upload_handles.next_result().await {
        let url = match join_res {
            Ok(Ok(url)) => url,
            Ok(Err(err)) => {
                let _ = tx.send(Err(err.with_locale(loc))).await;
                return false;
            }
            Err(join_err) => {
                let _ = tx
                    .send(Err(DomainError::internal(format!(
                        "image upload task failed: {join_err}"
                    ))
                    .with_locale(loc)))
                    .await;
                return false;
            }
        };
        if tx
            .send(Ok(TurnEvent::ImageUploaded(url.clone())))
            .await
            .is_err()
        {
            return false;
        }
        urls.push(url);
    }

    persist_turn_state(
        rt,
        PersistTurnInput {
            qq: input.qq,
            group: input.group,
            skip_context: input.skip_context,
            explicit_len: input.explicit_len,
            turn_messages: input.turn_messages,
            assistant_text: &text,
            image_count: urls.len(),
            model_id: &model_id,
            usage: &usage,
        },
    )
    .await;
    let reply = finalize_reply(urls, text);
    let _ = tx.send(Ok(TurnEvent::Done(reply))).await;
    true
}

static VERSUS_ALL_FAILED: rb_core::i18n::LocaleTable<&'static str> = rb_core::i18n::LocaleTable {
    zh: &"所有对比模型均执行失败",
    en: &"All contenders failed",
};

async fn evaluate_versus_and_persist(rt: &Runtime, plan: StandardPlan) -> Result<Reply> {
    let mut targets = Vec::with_capacity(1 + plan.versus.len());
    targets.push(plan.target.clone());
    targets.extend(plan.versus.iter().cloned());

    let futs = targets.iter().enumerate().map(|(idx, target)| {
        let rt_ref = rt;
        let plan_ref = &plan;
        async move {
            let started = Instant::now();
            let (img_opts, _) = extract_image_options(target, &plan_ref.effective_tags);
            let jev_rule = validate_target(target, &plan_ref.instructions)
                .ok()
                .flatten();
            let res = rt_ref
                .providers
                .generate(GenerateRequest {
                    target,
                    instructions: &plan_ref.instructions,
                    messages: &plan_ref.all_messages,
                    image_opts: img_opts.as_ref(),
                    jev_rule_yaml: jev_rule.as_deref(),
                    raw_msg: &plan_ref.raw_msg,
                    raw_ref: &plan_ref.raw_ref,
                    user_id: &plan_ref.qq,
                })
                .await;
            let latency = started.elapsed();
            let label = format_contender_label(idx, target);
            match res {
                Ok(out) => ContenderOutput {
                    label,
                    text: out.text,
                    images: out.images,
                    usage: out.usage,
                    latency,
                    err: None,
                },
                Err(err) => ContenderOutput {
                    label,
                    text: String::new(),
                    images: Vec::new(),
                    usage: Usage::default(),
                    latency,
                    err: Some(err.with_locale(plan_ref.locale)),
                },
            }
        }
    });

    let mut entries = join_all(futs).await;
    let succeeded = entries.iter().filter(|e| e.err.is_none()).count();
    if succeeded == 0 {
        let first_err = entries.into_iter().find_map(|e| e.err).unwrap_or_else(|| {
            DomainError::i18n(ErrorKind::Unavailable, |loc| *VERSUS_ALL_FAILED.get(loc))
                .with_locale(plan.locale)
        });
        return Err(first_err);
    }

    let mut judge_label = String::new();
    let mut judge_verdict = String::new();
    let mut judge_usage = Usage::default();
    if let Some(judge_target) = &plan.judge
        && succeeded >= 2
    {
        judge_label = judge_target.raw_spec().to_string();
        let judge_prompt = build_judge_prompt(plan.locale, &plan.judge_question, &entries);
        let judge_msgs = vec![Message {
            role: Role::User,
            parts: smallvec![Part::text(judge_prompt.clone())],
        }];
        match rt
            .providers
            .generate(GenerateRequest {
                target: judge_target,
                instructions: &[],
                messages: &judge_msgs,
                image_opts: None,
                jev_rule_yaml: None,
                raw_msg: &judge_prompt,
                raw_ref: "",
                user_id: &plan.qq,
            })
            .await
        {
            Ok(j_out) => {
                judge_verdict = j_out.text;
                judge_usage = j_out.usage;
            }
            Err(err) => {
                tracing::warn!(judge = %judge_label, %err, "versus judge failed");
            }
        }
    }

    let combined = format_versus_result(plan.locale, &entries, &judge_label, &judge_verdict);
    let total_usage = aggregate_versus_usage(&entries, &judge_usage);
    let mut all_images = Vec::new();
    for entry in &mut entries {
        if entry.err.is_none() {
            all_images.append(&mut entry.images);
        }
    }

    let mut model_id = String::from("arena:");
    for (idx, t) in targets.iter().enumerate() {
        if idx > 0 {
            model_id.push('+');
        }
        let _ = write!(model_id, "{}", t.raw_spec());
    }

    let urls = upload_images_and_drop(rt, all_images)
        .await
        .map_err(|e| e.with_locale(plan.locale))?;
    persist_turn_state(
        rt,
        PersistTurnInput {
            qq: &plan.qq,
            group: &plan.group,
            skip_context: plan.skip_context,
            explicit_len: plan.explicit_len,
            turn_messages: &plan.turn_messages,
            assistant_text: &combined,
            image_count: urls.len(),
            model_id: &model_id,
            usage: &total_usage,
        },
    )
    .await;
    Ok(finalize_reply(urls, combined))
}

async fn upload_image_to_s3(rt: &Runtime, img: ImageFile) -> Result<String> {
    let _media_permit = rt.http.acquire_media_permit().await?;
    let key = format!("{}.{}", uuid_v7(), image_ext(&img.media_type));
    let content_type = img.media_type;
    // Move `img.data` directly into S3 PutObject so the buffer is dropped immediately after upload.
    rt.s3.put(&key, img.data, &content_type).await?;
    rt.s3.presign_get(&key, Duration::from_hours(1))
}

async fn upload_single_image(rt: Arc<Runtime>, img: ImageFile) -> Result<String> {
    upload_image_to_s3(&rt, img).await
}

async fn upload_images_and_drop(rt: &Runtime, images: Vec<ImageFile>) -> Result<Vec<String>> {
    if images.is_empty() {
        return Ok(Vec::new());
    }
    let futs = images.into_iter().map(|img| upload_image_to_s3(rt, img));
    try_join_all(futs).await
}

fn image_ext(media_type: &str) -> &'static str {
    let lower = media_type.to_ascii_lowercase();
    if lower.contains("png") {
        "png"
    } else if lower.contains("webp") {
        "webp"
    } else if lower.contains("gif") {
        "gif"
    } else {
        "jpg"
    }
}

fn finalize_reply(urls: Vec<String>, text: String) -> Reply {
    if urls.is_empty() {
        Reply::text(text)
    } else {
        Reply::Images { urls, text }
    }
}

struct PersistTurnInput<'a> {
    qq: &'a str,
    group: &'a str,
    skip_context: bool,
    explicit_len: Option<u8>,
    turn_messages: &'a [Message],
    assistant_text: &'a str,
    image_count: usize,
    model_id: &'a str,
    usage: &'a Usage,
}

async fn persist_turn_state(rt: &Runtime, input: PersistTurnInput<'_>) {
    let db = rt.db.clone();
    let qq = input.qq.to_string();
    let group = input.group.to_string();
    let skip_context = input.skip_context;
    let effective_len = (!skip_context).then_some(input.explicit_len).flatten();
    let history_text: Option<String> = if skip_context {
        None
    } else if !input.assistant_text.trim().is_empty() {
        Some(input.assistant_text.to_string())
    } else if input.image_count > 0 {
        Some(format!("[Generated {} image(s)]", input.image_count))
    } else {
        None
    };

    let serialized_turn = if let Some(ref content) = history_text {
        let mut turn = input.turn_messages.to_vec();
        turn.push(Message {
            role: Role::Assistant,
            parts: smallvec![Part::text(rb_core::media::truncate_bytes_utf8(
                content,
                MAX_HISTORY_TEXT_BYTES,
            ))],
        });
        match rb_store::SessionsRepo::prepare_turn_json(&turn) {
            Ok(json) => json,
            Err(err) => {
                tracing::warn!(%err, qq = %qq, "serialize turn state failed");
                None
            }
        }
    } else {
        None
    };
    let model_owned = input.model_id.to_string();
    let usage_owned = input.usage.clone();

    let res = tokio::task::spawn_blocking(move || {
        let now = now_unix_secs();
        let sess = SessionKey {
            qq: &qq,
            group: &group,
        };
        if let Err(err) = db.sessions().persist_turn_state_json(
            sess,
            effective_len,
            serialized_turn.as_deref(),
            now + CONTEXT_TTL_SECS,
            &model_owned,
            &usage_owned,
            now + USAGE_TTL_SECS,
            now,
        ) {
            tracing::warn!(%err, qq = %qq, "persist turn state failed");
        }
    })
    .await;
    if let Err(err) = res {
        tracing::warn!(%err, "persist turn state blocking task failed");
    }
}
