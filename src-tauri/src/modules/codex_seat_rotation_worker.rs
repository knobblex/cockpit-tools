//! Testable workflow; the production adapter owns OAuth, ACLs and upstream I/O.
use super::*;
use std::{
    future::Future,
    time::{Duration, Instant},
};

pub trait Backend: Sync {
    fn now(&self) -> i64;
    fn member(&self, account: &str) -> Result<String, String>;
    fn holder(&self, members: &[Member]) -> impl Future<Output = Result<String, String>> + Send;
    fn candidates(&self) -> impl Future<Output = Result<Vec<String>, String>> + Send;
    fn check_holder_scope(&self, account: &str) -> impl Future<Output = Result<(), String>> + Send;
    fn check_scope(&self) -> impl Future<Output = Result<(), String>> + Send;
    // Configuration/probes may run while another forwarding mode is selected.
    // Automatic and ordinary next-member submissions follow the active strategy.
    fn check_rotation_policy(&self) -> impl Future<Output = Result<(), String>> + Send {
        async { Ok(()) }
    }
    fn snapshot(&self) -> impl Future<Output = Result<http::Snapshot, http::AdminError>> + Send;
    fn quota(
        &self,
        account: &str,
    ) -> impl Future<Output = Result<(QuotaEvidence, Option<i64>), QuotaReadError>> + Send;
    fn target_quota(
        &self,
        account: &str,
        _remaining: Duration,
        _pause: &PauseGuard,
    ) -> impl Future<Output = Result<(QuotaEvidence, Option<i64>), QuotaReadError>> + Send {
        self.quota(account)
    }
    fn probe(&self, account: &str) -> impl Future<Output = Result<(), String>> + Send;
    fn swap(&self, operation: &Operation) -> impl Future<Output = Result<(), String>> + Send;
}

pub fn pause_path(dir: &Path) -> PathBuf {
    dir.join("codex_premium_seat_rotation.pause")
}

/// An explicit switch may start while automation is paused. A subsequent
/// pause (including a failed state write) still interrupts that one attempt.
#[derive(Default)]
pub struct PauseGuard {
    existing: Option<String>,
}

impl PauseGuard {
    fn for_force(dir: &Path) -> Result<Self, String> {
        let existing = match std::fs::read_to_string(pause_path(dir)) {
            Ok(value) if value == "paused" || value.starts_with("paused:") => Some(value),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            _ => return Err("无法确认席位状态，请先重新核对并恢复".into()),
        };
        Ok(Self { existing })
    }

    pub fn requested(&self, dir: &Path) -> bool {
        match std::fs::read_to_string(pause_path(dir)) {
            Ok(value) => self.existing.as_ref() != Some(&value),
            Err(error) => error.kind() != std::io::ErrorKind::NotFound,
        }
    }
}

/// One read per real exhaustion episode. Failed reads never schedule another
/// request; a newer successful call or explicit configuration change rearms it.
#[derive(Default)]
pub struct RequestCheckGate {
    holder: Option<HolderContext>,
    attempted_at: Option<i64>,
    succeeded_at: Option<i64>,
}

#[derive(PartialEq, Eq)]
struct HolderContext {
    revision: u64,
    key: String,
    account: String,
    validated_at: Option<i64>,
}

pub fn is_exhaustion_error(status: u16, code: Option<&str>) -> bool {
    status == 429
        && matches!(
            code,
            Some("usage_limit_reached" | "insufficient_quota" | "quota_exceeded" | "subscription_sharing_usage_limit_exceeded")
        )
}

impl RequestCheckGate {
    pub fn synchronize(&mut self, state: &State) {
        let holder = state
            .config
            .as_ref()
            .filter(|config| config.enabled)
            .zip(state.holder_account_id.as_ref())
            .map(|(config, account)| HolderContext {
                revision: state.revision,
                key: config.api_key_id.clone(),
                account: account.clone(),
                validated_at: state.validated_at,
            });
        if self.holder != holder {
            self.holder = holder;
            self.attempted_at = None;
            self.succeeded_at = None;
        }
    }

    pub fn succeeded(&mut self, key: &str, account: &str, started_at_ms: i64) {
        if !self
            .holder
            .as_ref()
            .is_some_and(|holder| holder.key == key && holder.account == account)
        {
            return;
        }
        self.succeeded_at = Some(
            self.succeeded_at
                .map_or(started_at_ms, |at| at.max(started_at_ms)),
        );
        if self.attempted_at.is_some_and(|at| started_at_ms > at) {
            self.attempted_at = None;
        }
    }

    pub fn claim(
        &mut self,
        state: &State,
        key: &str,
        account: &str,
        status: u16,
        code: Option<&str>,
        started_at_ms: i64,
    ) -> bool {
        if !is_exhaustion_error(status, code)
            || state.paused
            || state.pending()
            || !state.allows(Some(key), account, false, started_at_ms / 1000)
            || !state
                .config
                .as_ref()
                .is_some_and(|c| c.enabled && c.api_key_id == key)
            || state.holder_account_id.as_deref() != Some(account)
        {
            return false;
        }
        self.synchronize(state);
        if self.succeeded_at.is_some_and(|at| at >= started_at_ms) || self.attempted_at.is_some() {
            return false;
        }
        self.attempted_at = Some(started_at_ms);
        true
    }
}

fn validate_identities<B: Backend>(backend: &B, op: &Operation) -> Result<(), String> {
    for (id, user) in [
        (&op.source_account_id, &op.source_user_id),
        (&op.target_account_id, &op.target_user_id),
    ] {
        if backend.member(id)? != *user {
            return Err("操作期间本地成员身份已改变，已暂停".into());
        }
    }
    Ok(())
}

/// One bounded pass, starting after the current holder in the effective key pool.
pub fn circular_candidates(ids: &[String], holder: &str) -> Result<Vec<String>, String> {
    let index = ids
        .iter()
        .position(|id| id == holder)
        .ok_or("当前高级成员已不在有效账号池中")?;
    Ok(ids
        .iter()
        .cycle()
        .skip(index + 1)
        .take(ids.len() - 1)
        .cloned()
        .collect())
}

async fn validate_operation_scope<B: Backend>(backend: &B, op: &Operation) -> Result<(), String> {
    backend.check_scope().await?;
    let ids = backend.candidates().await?;
    if !ids.contains(&op.source_account_id) || !ids.contains(&op.target_account_id) {
        return Err("来源或目标成员未通过 Key 的账号池、授权或模型资格校验，已停止操作".into());
    }
    validate_identities(backend, op)
}

/// A completed exhaustion-triggered swap followed by rapid exhaustion requires
/// human review. Keep the record across resume, configuration edits and restart.
fn pause_on_rapid_exhaustion(config: &Config, state: &mut State, now: i64) -> bool {
    let recent = state
        .operation
        .iter()
        .chain(state.history.iter())
        .filter(|op| {
            op.workspace_id == config.workspace_id
                && op.submitted_at.is_some()
                && !op.resolved_without_swap
                && op.exhaustion_triggered != Some(false)
        })
        .filter_map(|op| op.verified_at)
        .max()
        .is_some_and(|at| now.saturating_sub(at) < RAPID_EXHAUSTION_WINDOW_SECS);
    if recent {
        if state.pending() {
            state.cancel_prepared();
        }
        state.attention(format!(
            "{} 分钟内已因额度耗尽完成一次席位轮换，当前成员再次耗尽；已停止轮换，避免循环。请等待额度恢复后手动核对并恢复",
            RAPID_EXHAUSTION_WINDOW_SECS / 60
        ));
        state.next_check_at = None;
    }
    recent
}

pub async fn step<B: Backend>(
    dir: &Path,
    config: &Config,
    state: &mut State,
    backend: &B,
) -> Result<(), String> {
    if state.paused && !state.pending() {
        state.next_check_at = None;
        return Ok(());
    }
    let result = step_with_trigger(dir, config, state, backend, false).await;
    finish_attempt(state);
    result
}

fn finish_attempt(state: &mut State) {
    state.next_check_at = None;
    if !state.paused
        && (state.pending()
            || state.config.as_ref().is_some_and(|config| {
                config.enabled && (state.phase != Phase::Ready || state.validated_at.is_none())
            }))
    {
        let message = state
            .message
            .clone()
            .unwrap_or_else(|| "席位验证尚未完成".into());
        state.attention(format!("{message}；请手动重新核对并恢复"));
    }
}

/// Only an active, explicitly requested attempt may refresh administrator authorization.
pub fn can_refresh_admin(state: &State) -> bool {
    !state.paused
}

async fn read_snapshot<B: Backend>(
    backend: &B,
    state: &mut State,
    retry: bool,
) -> Result<Option<http::Snapshot>, String> {
    match backend.snapshot().await {
        Ok(snapshot) => Ok(Some(snapshot)),
        Err(error) if retry && error.retryable() => {
            // Failed reads cannot establish a new holder or authorize a mutation.
            state.message = Some(format!("只读核对暂时失败，请手动核对：{error}"));
            state.next_check_at = None;
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

async fn verify_holder<B: Backend>(
    backend: &B,
    state: &mut State,
    holder: &str,
    counts: &BTreeMap<String, u64>,
) -> Result<bool, String> {
    if state.holder_account_id.as_deref() != Some(holder) || state.validated_at.is_none() {
        backend.probe(holder).await?;
        let Some((after_probe, after_counts)) = read_snapshot(backend, state, true).await? else {
            return Ok(false);
        };
        if backend.holder(&after_probe).await? != holder || &after_counts != counts {
            return Err("初次验证期间席位分配或数量已变化，拒绝发布路由".into());
        }
    }
    backend.check_scope().await?;
    if !backend.candidates().await?.iter().any(|id| id == holder) {
        return Err("当前高级成员已离开有效账号池".into());
    }
    Ok(true)
}

/// Reuse the last verified holder while its local scope is intact. Only quota
/// exhaustion reaches the remote seat checks below; verification is not a lease
/// that a management API outage can expire.
async fn check_verified_holder<B: Backend>(
    dir: &Path,
    config: &Config,
    state: &mut State,
    backend: &B,
) -> Result<bool, String> {
    let holder = state.holder_account_id.clone().ok_or("持席成员缺失")?;
    if Some(backend.member(&holder)?) != state.holder_user_id {
        return Err("已验证的持席成员身份已变化，请核对后恢复".into());
    }
    backend.check_holder_scope(&holder).await?;
    let (evidence, reset) = match backend.quota(&holder).await {
        Ok(quota) => quota,
        Err(error) if error.preserves_publication() => {
            state.message = Some(format!(
                "额度核对失败，保留当前已验证路由；请按需手动核对：{}",
                String::from(error)
            ));
            state.next_check_at = None;
            return Ok(true);
        }
        Err(error) => return Err(error.into()),
    };
    let paused = state.paused || pause_path(dir).exists();
    state.paused = paused;
    match evidence {
        QuotaEvidence::Available => {
            state.phase = Phase::Ready;
            state.exhausted_until.remove(&holder);
            state.message = Some(
                if paused {
                    "调换已暂停，当前高级成员已验证，按实际请求处理额度耗尽"
                } else {
                    "高级成员已验证，按实际请求处理额度耗尽"
                }
                .into(),
            );
            state.next_check_at = None;
            Ok(true)
        }
        QuotaEvidence::Unknown => {
            // Unknown is not exhaustion. An exhausted holder also stays blocked
            // until a later read positively confirms availability.
            state.message =
                Some("实时额度暂时未知，保留当前持席状态；未安排自动重试或席位调换".into());
            state.next_check_at = None;
            Ok(true)
        }
        QuotaEvidence::Exhausted => {
            state.phase = Phase::Idle;
            state
                .exhausted_until
                .insert(holder, reset.ok_or("耗尽窗口缺少重置时间")?);
            if paused {
                state.paused = true;
                state.message = Some("调换已暂停，当前成员额度已耗尽，请手动核对恢复".into());
                state.next_check_at = None;
                return Ok(true);
            }
            if pause_on_rapid_exhaustion(config, state, backend.now()) {
                return Ok(true);
            }
            if state
                .operation
                .as_ref()
                .and_then(|op| op.submitted_at)
                .is_some_and(|at| backend.now().saturating_sub(at) < MIN_SWAP_INTERVAL_SECS)
            {
                state.message = Some(format!(
                    "额度耗尽，等待最短调换间隔（{} 秒）；平台限制仍优先",
                    MIN_SWAP_INTERVAL_SECS
                ));
                state.next_check_at = None;
                return Ok(true);
            }
            Ok(false)
        }
    }
}

pub fn check_manual_next(
    dir: &Path,
    config: &Config,
    state: &State,
    now: i64,
) -> Result<(), String> {
    if !config.enabled || state.config.as_ref() != Some(config) {
        return Err("请先保存并启用席位调换配置".into());
    }
    if state.pending() {
        return Err("已有未完成的席位操作，请先核对结果".into());
    }
    if state.paused || pause_path(dir).exists() {
        return Err("席位调换已暂停，请先重新核对并恢复".into());
    }
    let holder = state
        .holder_account_id
        .as_deref()
        .ok_or("当前高级成员尚未验证")?;
    if !state.allows(Some(&config.api_key_id), holder, false, now) {
        return Err("当前高级成员尚未验证或额度已不可用，请先重新核对并恢复".into());
    }
    if state
        .operation
        .as_ref()
        .and_then(|op| op.submitted_at)
        .is_some_and(|at| now.saturating_sub(at) < MIN_SWAP_INTERVAL_SECS)
    {
        return Err(format!(
            "尚未达到最短调换间隔（{} 秒）",
            MIN_SWAP_INTERVAL_SECS
        ));
    }
    Ok(())
}

/// One explicit attempt; no queued intent survives a failed preparation.
pub async fn switch_next<B: Backend>(
    dir: &Path,
    config: &Config,
    state: &mut State,
    backend: &B,
) -> Result<(), String> {
    check_manual_next(dir, config, state, backend.now())?;
    let result = step_with_trigger(dir, config, state, backend, true).await;
    finish_manual_attempt(state, result)
}

pub fn check_force_confirmation(
    state: &State,
    target: &str,
    confirmation: &ForceSwitchConfirmation,
) -> Result<(), String> {
    if state.pending() {
        return Err("已有未完成的席位操作，请先核对结果".into());
    }
    if target.trim().is_empty()
        || confirmation.holder_account_id.trim().is_empty()
        || confirmation.holder_account_id == target
        || state.revision != confirmation.revision
    {
        return Err("请重新确认强制切换的来源成员、目标与配置".into());
    }
    Ok(())
}

pub async fn switch_next_forced<B: Backend>(
    dir: &Path,
    config: &Config,
    state: &mut State,
    backend: &B,
    target: &str,
    confirmation: &ForceSwitchConfirmation,
) -> Result<(), String> {
    check_force_confirmation(state, target, confirmation)?;
    if state.config.as_ref() != Some(config) {
        return Err("席位配置已变化，请重新确认".into());
    }
    let pause = PauseGuard::for_force(dir)?;
    state.paused |= pause.existing.is_some();
    backend.check_scope().await?;
    let (members, counts) = backend.snapshot().await?;
    let holder = backend.holder(&members).await?;
    if state.phase == Phase::Ready && state.holder_account_id.as_ref() != Some(&holder) {
        // A changed remote holder invalidates the previously published route.
        state.phase = Phase::Idle;
        state.validated_at = None;
        state.holder_account_id = Some(holder.clone());
        state.holder_user_id = Some(backend.member(&holder)?);
        state.message = Some("远端持席成员已变化，等待验证".into());
    }
    if holder != confirmation.holder_account_id {
        return Err("远端持席成员已变化，请重新确认来源与目标".into());
    }
    if !backend.candidates().await?.iter().any(|id| id == target) {
        return Err("强制切换目标已不在有效候选池中，请重新选择".into());
    }
    let user = backend.member(target)?;
    if !members
        .iter()
        .any(|member| member.id == user && member.eligible() && member.seat_type == "default")
    {
        return Err("指定目标的成员或席位状态不满足调换条件".into());
    }
    let operation = prepare_operation(backend, config, holder, (target.to_owned(), user), counts)?;
    let result = submit_swap(
        dir,
        config,
        state,
        backend,
        operation,
        Submission::Forced(pause),
    )
    .await;
    if result.is_err()
        && state
            .operation
            .as_ref()
            .is_some_and(|op| op.submitted_at.is_none())
    {
        state.cancel_prepared();
    }
    finish_manual_attempt(state, result)
}

fn finish_manual_attempt(state: &mut State, result: Result<(), String>) -> Result<(), String> {
    finish_attempt(state);
    if let Err(error) = &result {
        state.attention(error.clone());
    }
    result
}

async fn step_with_trigger<B: Backend>(
    dir: &Path,
    config: &Config,
    state: &mut State,
    backend: &B,
    manual: bool,
) -> Result<(), String> {
    if !manual
        && !state.pending()
        && state.validated_at.is_some()
        && matches!(state.phase, Phase::Ready | Phase::Idle)
        && check_verified_holder(dir, config, state, backend).await?
    {
        return Ok(());
    }
    // A submitted operation is still readable after its team/key eligibility is
    // revoked. Eligibility is checked again before any probe or publication.
    if !state.pending() {
        backend.check_scope().await?;
    }
    let retry_read = !manual && !state.pending();
    let Some((members, counts)) = read_snapshot(backend, state, retry_read).await? else {
        return Ok(());
    };
    if state.pending() {
        let op = state.operation.clone().ok_or("席位操作缺失")?;
        validate_identities(backend, &op)?;
        if op.submitted_at.is_none() {
            // A crash before POST cancels preparation; never resurrect a stale drain.
            state.cancel_prepared();
            state.attention("上次任务在提交前中断，席位未提交变更，请重新核对后恢复");
            return Ok(());
        }
        return match reconcile(&op, &members, &counts) {
            Pair::After => {
                state.phase = Phase::Verifying;
                if state.paused {
                    state
                        .message
                        .get_or_insert_with(|| "远端已完成调换，等待恢复后验证目标成员".into());
                    return Ok(());
                }
                if backend.holder(&members).await? != op.target_account_id {
                    return Err("未决操作的目标不再是账号池内唯一高级成员，拒绝验证".into());
                }
                verify_target(dir, state, backend, &PauseGuard::default()).await
            }
            Pair::Before => {
                state.attention("已提交操作尚未观察到调换结果；不会重发，请在成员管理中核对后恢复");
                Ok(())
            }
            Pair::Conflict => {
                Err("远端席位或数量与操作记录冲突，已暂停；不会覆盖管理员变更".into())
            }
        };
    }
    let holder = backend.holder(&members).await?;
    if state
        .holder_account_id
        .as_ref()
        .is_some_and(|old| old != &holder)
    {
        return Err("管理员已改变高级席位分配，请核对并手动恢复".into());
    }
    let (evidence, reset) = match backend.quota(&holder).await {
        Ok(quota) => quota,
        Err(error) if !manual && error.retryable() => {
            // Initial validation and switching still require a successful read.
            state.message = Some(format!(
                "只读额度核对暂时失败，请手动核对：{}",
                String::from(error)
            ));
            state.next_check_at = None;
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    if state.paused || pause_path(dir).exists() {
        if state.phase == Phase::Ready && !state.pending() {
            match evidence {
                QuotaEvidence::Available => {
                    if !verify_holder(backend, state, &holder, &counts).await? {
                        return Ok(());
                    }
                    state.validated_at = Some(backend.now());
                    state.phase = Phase::Ready;
                    state.message =
                        Some("调换已暂停，当前高级成员已验证，按实际请求处理额度耗尽".into());
                    state.next_check_at = None;
                }
                QuotaEvidence::Unknown | QuotaEvidence::Exhausted => {
                    // Without retained verification, legacy paused holders stay
                    // unpublished until a full check succeeds.
                    state.validated_at = None;
                    state.phase = Phase::Idle;
                    state.message = Some("调换已暂停，当前成员额度未确认可用，请手动核对".into());
                    state.next_check_at = None;
                }
            }
        } else {
            state.attention("调换已暂停，当前成员未确认额度可用");
        }
        return Ok(());
    }
    match evidence {
        QuotaEvidence::Unknown => {
            if manual {
                return Err("实时订阅窗口无法判断；未提交席位调换".into());
            }
            state.phase = Phase::Idle;
            state.message = Some("实时订阅窗口无法判断；请手动核对，未提交席位调换".into());
            state.next_check_at = None;
            return Ok(());
        }
        QuotaEvidence::Available if !manual => {
            if !verify_holder(backend, state, &holder, &counts).await? {
                return Ok(());
            }
            if pause_path(dir).exists() {
                return Ok(());
            }
            state.holder_account_id = Some(holder);
            state
                .exhausted_until
                .remove(state.holder_account_id.as_deref().ok_or("持席成员缺失")?);
            state.holder_user_id =
                Some(backend.member(state.holder_account_id.as_deref().ok_or("持席成员缺失")?)?);
            state.validated_at = Some(backend.now());
            state.phase = Phase::Ready;
            state.message = Some("高级成员已验证，按实际请求处理额度耗尽".into());
            state.next_check_at = None;
            return Ok(());
        }
        QuotaEvidence::Available | QuotaEvidence::Exhausted => {}
    }
    if evidence == QuotaEvidence::Exhausted {
        state.phase = Phase::Idle;
        state.holder_account_id = Some(holder.clone());
        let reset = reset.ok_or("耗尽窗口缺少重置时间")?;
        state.exhausted_until.insert(holder.clone(), reset);
        if pause_on_rapid_exhaustion(config, state, backend.now()) {
            return Ok(());
        }
    }
    if state
        .operation
        .as_ref()
        .and_then(|o| o.submitted_at)
        .is_some_and(|at| backend.now() - at < MIN_SWAP_INTERVAL_SECS)
    {
        state.message = Some(format!(
            "额度耗尽，等待最短调换间隔（{} 秒）；平台限制仍优先",
            MIN_SWAP_INTERVAL_SECS
        ));
        state.next_check_at = None;
        return Ok(());
    }
    let mut target = None;
    let mut excluded = Vec::new();
    let ids = backend.candidates().await?;
    let order = if manual || config.use_api_key_pool {
        circular_candidates(&ids, &holder)?
    } else {
        ids
    };
    for id in &order {
        if id == &holder {
            continue;
        }
        let user = backend.member(id)?;
        if !members
            .iter()
            .any(|member| member.id == user && member.eligible() && member.seat_type == "default")
        {
            excluded.push(format!("{id}: 当前席位或成员状态不满足条件"));
            continue;
        }
        if state
            .exhausted_until
            .get(id)
            .is_some_and(|at| *at > backend.now())
        {
            excluded.push(format!("{id}: 已知额度窗口尚未重置"));
            continue;
        }
        // Check valid authorization now. A standard seat's current zero balance
        // does not predict its premium entitlement after swapping.
        let quota = match backend.quota(id).await {
            Ok(quota) => quota,
            Err(_) => {
                excluded.push(format!("{id}: 授权或实时额度查询不可用"));
                continue;
            }
        };
        if state.exhausted_until.contains_key(id) && quota.0 != QuotaEvidence::Available {
            excluded.push(format!("{id}: 尚未确认额度恢复"));
            continue;
        }
        target = Some((id.clone(), user));
        break;
    }
    let Some(target) = target else {
        if manual {
            state.message = Some(format!(
                "暂无可用的下一位成员，未调换席位。{}",
                excluded.join("；")
            ));
            state.next_check_at = None;
            return Ok(());
        }
        state.message = Some(format!(
            "额度耗尽，暂无可用候选，保留现有席位，请手动核对。{}",
            excluded.join("；")
        ));
        state.next_check_at = None;
        return Ok(());
    };
    let operation = prepare_operation(backend, config, holder, target, counts)?;
    let submission = if manual {
        Submission::Next
    } else {
        Submission::Exhaustion
    };
    submit_swap(dir, config, state, backend, operation, submission).await
}

fn prepare_operation<B: Backend>(
    backend: &B,
    config: &Config,
    holder: String,
    target: (String, String),
    counts: BTreeMap<String, u64>,
) -> Result<Operation, String> {
    let source = backend.member(&holder)?;
    Ok(Operation {
        id: uuid::Uuid::new_v4().to_string(),
        workspace_id: config.workspace_id.clone(),
        source_account_id: holder,
        target_account_id: target.0,
        source_user_id: source,
        target_user_id: target.1,
        before_counts: counts,
        created_at: backend.now(),
        submitted_at: None,
        exhaustion_triggered: None,
        probe_started: false,
        verified_at: None,
        resolved_without_swap: false,
    })
}

enum Submission {
    Exhaustion,
    Next,
    Forced(PauseGuard),
}

async fn submit_swap<B: Backend>(
    dir: &Path,
    config: &Config,
    state: &mut State,
    backend: &B,
    operation: Operation,
    submission: Submission,
) -> Result<(), String> {
    let ordinary_pause = PauseGuard::default();
    let pause = match &submission {
        Submission::Forced(baseline) => baseline,
        _ => &ordinary_pause,
    };
    let holder = operation.source_account_id.clone();
    let target = operation.target_account_id.clone();
    if let Some(previous) = state.operation.replace(operation) {
        state.history.push(previous);
        if state.history.len() > 50 {
            state.history.remove(0);
        }
    }
    state.phase = Phase::Draining;
    state.next_check_at = None;
    save(dir, state)?;
    let deadline = Instant::now() + Duration::from_secs(DRAIN_TIMEOUT_SECS);
    let _drain = loop {
        if pause.requested(dir) {
            state.cancel_prepared();
            state.paused = true;
            return Ok(());
        }
        match drain_lock(dir, &holder) {
            Ok(lock) => break lock,
            Err(_) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(250)).await
            }
            Err(_) => {
                state.cancel_prepared();
                return Err("等待在途请求超时，已取消尚未提交的调换".into());
            }
        }
    };
    // Recheck both local authorization and remote state after draining.
    validate_operation_scope(backend, state.operation.as_ref().ok_or("操作缺失")?).await?;
    let (latest_members, latest_counts) = backend.snapshot().await?;
    if reconcile(
        state.operation.as_ref().ok_or("席位操作缺失")?,
        &latest_members,
        &latest_counts,
    ) != Pair::Before
        || backend.holder(&latest_members).await? != holder
    {
        return Err("等待期间远端席位已变化，已取消提交".into());
    }
    let mut exhausted = false;
    if !matches!(submission, Submission::Forced(_)) {
        let (latest_quota, latest_reset) = backend.quota(&holder).await?;
        exhausted = latest_quota == QuotaEvidence::Exhausted;
        if matches!(submission, Submission::Next) {
            if latest_quota == QuotaEvidence::Unknown {
                state.cancel_prepared();
                return Err("提交前无法确认来源成员的实时额度，已取消手动调换".into());
            }
            if exhausted {
                let Some(reset) = latest_reset else {
                    state.cancel_prepared();
                    return Err("来源成员耗尽窗口缺少重置时间，已取消手动调换".into());
                };
                state.exhausted_until.insert(holder.clone(), reset);
            }
        } else if !exhausted {
            state.cancel_prepared();
            state.message = Some("额度已恢复或不再确定耗尽，取消调换".into());
            return Ok(());
        }
        if exhausted && pause_on_rapid_exhaustion(config, state, backend.now()) {
            return Ok(());
        }
    }
    validate_operation_scope(backend, state.operation.as_ref().ok_or("操作缺失")?).await?;
    if pause.requested(dir) {
        state.cancel_prepared();
        state.paused = true;
        return Ok(());
    }
    if !matches!(submission, Submission::Forced(_)) {
        if let Err(error) = backend.check_rotation_policy().await {
            state.cancel_prepared();
            return Err(error);
        }
    }
    let operation = state.operation.as_mut().ok_or("席位操作缺失")?;
    operation.exhaustion_triggered = Some(exhausted);
    operation.submitted_at = Some(backend.now());
    state.phase = Phase::Submitted;
    save(dir, state)?;
    if pause.requested(dir) {
        // This worker has not sent the POST. Record the known outcome so the
        // user can choose again without reconciling a swap that never ran.
        state.operation.as_mut().ok_or("席位操作缺失")?.submitted_at = None;
        state.cancel_prepared();
        state.paused = true;
        state.message = Some("收到新的暂停请求，已取消尚未提交的调换".into());
        return Ok(());
    }
    let post_error = backend
        .swap(state.operation.as_ref().ok_or("席位操作缺失")?)
        .await
        .err();
    let (after, after_counts) = backend.snapshot().await?;
    match reconcile(
        state.operation.as_ref().ok_or("席位操作缺失")?,
        &after,
        &after_counts,
    ) {
        Pair::After => {
            state.phase = Phase::Verifying;
            save(dir, state)?;
            if pause.requested(dir) {
                state.paused = true;
                return Ok(());
            }
            if backend.holder(&after).await? != target {
                return Err("调换后目标不再是账号池内唯一高级成员，拒绝验证".into());
            }
            verify_target(dir, state, backend, pause).await
        }
        Pair::Before => {
            Err(post_error.unwrap_or_else(|| "调换提交后尚未观察到结果；已暂停，不会重发".into()))
        }
        Pair::Conflict => Err("调换后席位或数量冲突，已暂停，不自动补偿或购买".into()),
    }
}

async fn verify_target<B: Backend>(
    dir: &Path,
    state: &mut State,
    backend: &B,
    pause: &PauseGuard,
) -> Result<(), String> {
    let op = state.operation.clone().ok_or("验证操作缺失")?;
    validate_operation_scope(backend, &op).await?;
    let remaining = VERIFY_TIMEOUT_SECS.saturating_sub(
        backend
            .now()
            .saturating_sub(op.submitted_at.unwrap_or(op.created_at)),
    );
    let (evidence, _) = backend
        .target_quota(
            &op.target_account_id,
            Duration::from_secs(remaining.max(0) as u64),
            pause,
        )
        .await?;
    if pause.requested(dir) {
        state.paused = true;
        state.message = Some("席位已调换，等待手动核对目标成员".into());
        return Ok(());
    }
    if evidence != QuotaEvidence::Available {
        if backend.now() - op.submitted_at.unwrap_or(op.created_at) < VERIFY_TIMEOUT_SECS {
            state.message =
                Some("席位已调换，目标成员实时额度尚未生效；请手动核对，暂不发布路由".into());
            state.next_check_at = None;
            return Ok(());
        }
        return Err("调换后目标成员额度未通过验证，已暂停；不会连续调换给其他成员".into());
    }
    if op.probe_started {
        return Err("上次业务探测未确认完成，请核对后手动恢复；不会自动重复探测".into());
    }
    state
        .operation
        .as_mut()
        .ok_or("验证操作缺失")?
        .probe_started = true;
    save(dir, state)?;
    backend.probe(&op.target_account_id).await?;
    validate_operation_scope(backend, &op).await?;
    let (members, counts) = backend.snapshot().await?;
    if reconcile(&op, &members, &counts) != Pair::After
        || backend.holder(&members).await? != op.target_account_id
    {
        return Err("验证期间席位分配发生变化，拒绝发布路由".into());
    }
    if backend.quota(&op.target_account_id).await?.0 != QuotaEvidence::Available {
        return Err("目标成员在业务探测后不再确认额度可用，拒绝发布路由".into());
    }
    validate_operation_scope(backend, &op).await?;
    if pause.requested(dir) {
        state.paused = true;
        return Ok(());
    }
    state.operation.as_mut().ok_or("验证操作缺失")?.verified_at = Some(backend.now());
    // Only successful post-swap quota and business verification supersedes this
    // member's historical cooldown. Failed/paused attempts retain the evidence.
    state.exhausted_until.remove(&op.target_account_id);
    state.holder_account_id = Some(op.target_account_id);
    state.holder_user_id = Some(op.target_user_id);
    state.validated_at = Some(backend.now());
    state.phase = Phase::Ready;
    state.message = Some("已切换席位，目标成员的身份、实时额度与定向请求均验证成功".into());
    state.next_check_at = None;
    Ok(())
}
