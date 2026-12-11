// Included in codex_local_access so the coordinator uses the same ACL and probe path.
use crate::modules::codex_seat_rotation as seat;

static SEAT_REQUEST_CHECK_GATE: OnceLock<Mutex<seat::worker::RequestCheckGate>> = OnceLock::new();

fn seat_rotation_selected(collection: &CodexLocalAccessCollection) -> bool {
    collection.forwarding_policy.mode
        == crate::models::codex_local_access::CodexForwardingMode::PremiumRotation
}

// Apply the public policy to a routing snapshot only. Keep persisted coordination
// and pending source/target barriers intact when another policy is selected.
fn seat_state_for_policy(
    collection: &CodexLocalAccessCollection,
    mut state: seat::State,
    internal: bool,
) -> Result<seat::State, native_contract::ServiceError> {
    if seat_rotation_selected(collection) {
        if !internal && !state.config.as_ref().is_some_and(|config| config.enabled) {
            return Err(native_error(503, "premium_seat_not_configured", "Configure and enable premium seat rotation before selecting this forwarding policy"));
        }
    } else if let Some(config) = state.config.as_mut() {
        config.enabled = false;
    }
    Ok(state)
}

fn seat_dir() -> Result<PathBuf, String> {
    account::get_data_dir()
}
fn seat_now() -> i64 {
    chrono::Utc::now().timestamp()
}
fn seat_pause_path(dir: &Path) -> PathBuf {
    dir.join("codex_premium_seat_rotation.pause")
}

pub fn get_premium_seat_rotation() -> Result<seat::State, String> {
    seat::load(&seat_dir()?)
}

async fn seat_collection(config: &seat::Config) -> Result<CodexLocalAccessCollection, String> {
    ensure_runtime_loaded_without_start().await?;
    let collection = gateway_runtime()
        .lock()
        .await
        .collection
        .clone()
        .ok_or("API 服务尚未配置")?;
    if !collection.enabled || collection.gateway_mode != CodexLocalAccessGatewayMode::Native {
        return Err("高级席位调换需要已启用的原生 Rust API 网关".into());
    }
    let key = collection
        .api_keys
        .iter()
        .find(|k| k.id == config.api_key_id && k.enabled)
        .ok_or("选中的 API Key 不存在或已禁用")?;
    // Initial version intentionally supports a single OAuth pool. Provider and
    // model-routing keys need a separate scope policy before they can be managed.
    if key.model_routing.is_some() || key.provider_gateway.is_some() {
        return Err("初版席位调换只支持普通 OAuth 账号池 Key".into());
    }
    Ok(collection)
}

fn seat_probe_model(
    config: &seat::Config,
    collection: &CodexLocalAccessCollection,
    key: &CodexLocalAccessApiKey,
    account: &CodexAccount,
) -> Result<String, String> {
    // Use the native service's existing catalog, scoped to this exact member.
    // No image-model append, cross-account fallback, or paid trial enumeration.
    let discovered = if config.probe_model.trim().is_empty() {
        // A standard member must be discoverable before promotion. Directed
        // validation keeps key/model ACLs but is outside public forwarding policy.
        let mut probe_collection = collection.clone();
        probe_collection.forwarding_policy = Default::default();
        let catalog = native_catalog(&probe_collection, Some(key), std::slice::from_ref(account))
            .map_err(|_| "无法读取目标成员的模型目录")?;
        catalog["models"]
            .as_array()
            .ok_or("目标成员的模型目录格式无效")?
            .iter()
            .filter(|model| model["visibility"] != "hide")
            .filter_map(|model| model["slug"].as_str().map(str::to_owned))
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    seat::select_probe_model(&config.probe_model, discovered, |exposed| {
        let model = native_model_for_key(collection, Some(key), exposed).ok()?;
        let plan = native_model_route_plan(collection, Some(key), &model).ok()?;
        if plan.provider || !plan.account_ids.contains(&account.id) {
            return None;
        }
        let upstream = native_operation_model(collection, &plan, account, None, false)?;
        if (config.probe_model.trim().is_empty() && native_is_reserve_model(&upstream))
            || native_excluded(&collection.excluded_models, &upstream)
            || native_excluded(&key.excluded_models, &upstream)
            || collection.account_model_rules.iter().any(|rule| {
                rule.account_id == account.id
                    && [
                        exposed,
                        model.as_str(),
                        plan.model.as_str(),
                        upstream.as_str(),
                    ]
                    .iter()
                    .any(|name| native_excluded(&rule.excluded_models, name))
            })
        {
            return None;
        }
        Some(model)
    })
}

fn seat_candidate_ids(
    config: &seat::Config,
    collection: &CodexLocalAccessCollection,
) -> Result<Vec<String>, String> {
    let key = collection
        .api_keys
        .iter()
        .find(|k| k.id == config.api_key_id && k.enabled)
        .ok_or("选中的 API Key 不存在或已禁用")?;
    let pool = native_scoped_account_ids(collection, Some(key));
    let requested = if config.use_api_key_pool {
        &pool
    } else {
        &config.member_account_ids
    };
    let local_accounts =
        codex_account::list_accounts_checked().map_err(|_| "无法完整读取本地账号")?;
    let mut candidates = Vec::new();
    let mut users = HashSet::new();
    for id in requested {
        let eligible = (|| -> Result<CodexAccount, String> {
            if !pool.contains(id) {
                return Err("成员超出了 API Key 当前有效账号池".into());
            }
            if collection.official_account_bindings.contains_key(id) {
                return Err("席位调换需要成员使用本地 OAuth 接入方式".into());
            }
            let account = seat_team_member_account(config, id)?;
            if local_accounts.iter().any(|other| {
                other.id != account.id
                    && !other.is_api_key_auth()
                    && !other.is_agent_identity_auth()
                    && other.account_id == account.account_id
                    && other.user_id == account.user_id
            }) {
                return Err("工作区成员存在重复本地授权，无法完整排空在途请求".into());
            }
            seat_probe_model(config, collection, key, &account)?;
            Ok(account)
        })();
        match eligible {
            Ok(account) if users.insert(account.user_id.clone()) => candidates.push(id.clone()),
            Ok(_) if !config.use_api_key_pool => return Err("多个本地账号对应同一成员".into()),
            Err(error) if !config.use_api_key_pool => return Err(error),
            _ => {}
        }
    }
    Ok(candidates)
}

fn seat_check_holder_scope(
    config: &seat::Config,
    collection: &CodexLocalAccessCollection,
    id: &str,
) -> Result<(), String> {
    if !config.use_api_key_pool && !config.member_account_ids.iter().any(|member| member == id) {
        return Err("当前高级成员已离开配置的授权账号池".into());
    }
    let account = seat_team_member_account(config, id)?;
    if !native_eligible(&account) {
        return Err("当前高级成员授权无法用于原生模型请求".into());
    }
    // A dormant candidate's missing credentials or model access must not stop
    // the current holder. Reuse all pool/model/identity checks for this member
    // only; the complete candidate set is checked when a switch is prepared.
    let mut holder_scope = config.clone();
    holder_scope.use_api_key_pool = false;
    holder_scope.member_account_ids = vec![id.to_string()];
    seat_candidate_ids(&holder_scope, collection).map(|_| ())
}

fn seat_member_account(config: &seat::Config, id: &str) -> Result<CodexAccount, String> {
    let account = codex_account::load_account(id).ok_or("席位成员的本地账号已不存在")?;
    if account.is_api_key_auth()
        || account.is_agent_identity_auth()
        || account.is_web_session_auth()
        || native_is_chatgpt_plan_account(&account)
        || account.account_id.as_deref() != Some(config.workspace_id.as_str())
        || account.user_id.as_deref().is_none_or(str::is_empty)
    {
        return Err("席位成员必须是同一工作区、具备明确成员 ID 的 OAuth 账号".into());
    }
    Ok(account)
}

fn seat_require_team_identity(account: &CodexAccount) -> Result<(), String> {
    if !seat::has_team_identity(
        account.plan_type.as_deref(),
        account.account_structure.as_deref(),
    ) {
        return Err("高级席位自动调换仅限已确认的团队工作区账号；个人账号或团队身份未知时不可启用，请先刷新账号资料".into());
    }
    Ok(())
}

fn seat_team_member_account(config: &seat::Config, id: &str) -> Result<CodexAccount, String> {
    let account = seat_member_account(config, id)?;
    seat_require_team_identity(&account)?;
    Ok(account)
}

async fn seat_confirm_team_member(config: &seat::Config, id: &str) -> Result<CodexAccount, String> {
    let original = seat_team_member_account(config, id)?;
    seat_confirm_team_profile(original).await
}

// Callers establish a team candidate before preparing/refreshing credentials.
// The refresh itself may change the plan; only the real workspace profile may
// establish its stable structure, and explicit personal metadata still wins.
async fn seat_confirm_team_profile(original: CodexAccount) -> Result<CodexAccount, String> {
    if seat::has_personal_structure(original.account_structure.as_deref()) {
        return Err("个人工作区不能启用或继续高级席位调换".into());
    }
    if seat::has_team_identity(None, original.account_structure.as_deref()) {
        return Ok(original);
    }
    // A seat-specific quota response may replace `team` with `prolite`. Fill the
    // existing workspace-structure field from its real profile before that can
    // happen; never invent a persistent trust marker from a plan name.
    let refreshed = codex_account::refresh_account_profile(&original.id)
        .await
        .map_err(|_| "无法核对团队工作区资料，请先刷新账号资料后重试")?;
    if refreshed.account_id != original.account_id || refreshed.user_id != original.user_id {
        return Err("核对团队资料时成员或工作区身份发生变化，已停止席位操作".into());
    }
    if !seat::has_team_identity(None, refreshed.account_structure.as_deref()) {
        return Err("远端资料未确认团队工作区结构，不能启用或继续高级席位调换".into());
    }
    Ok(refreshed)
}

async fn seat_admin_api(
    config: &seat::Config,
) -> Result<seat::http::AdminApi, seat::http::AdminError> {
    let admin = timeout(
        Duration::from_secs(30),
        codex_account::prepare_account_for_quota_query(&config.admin_account_id),
    )
    .await
    .map_err(|_| seat::http::AdminError::connection("管理员授权准备超时"))?
    .map_err(|_| "无法准备管理员授权，请重新登录")?;
    seat_admin_api_for_account(config, &admin)
        .await
        .map_err(Into::into)
}

async fn seat_admin_api_for_account(
    config: &seat::Config,
    admin: &CodexAccount,
) -> Result<seat::http::AdminApi, String> {
    if admin.is_api_key_auth()
        || admin.is_agent_identity_auth()
        || admin.is_web_session_auth()
        || admin.account_id.as_deref() != Some(config.workspace_id.as_str())
    {
        return Err("管理员必须使用目标工作区的 OAuth 授权".into());
    }
    let builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(25))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never());
    let client = crate::modules::codex_proxy_runtime::client_builder(admin, builder)
        .await
        .map_err(|_| "无法准备管理员网络连接")?
        .build()
        .map_err(|_| "无法创建管理员网络连接")?;
    seat::http::AdminApi::new(
        client,
        &admin.tokens.access_token,
        &config.workspace_id,
        admin.token_generation,
    )
}

async fn seat_admin_snapshot(
    config: &seat::Config,
    api: &mut seat::http::AdminApi,
) -> Result<seat::http::Snapshot, seat::http::AdminError> {
    api.snapshot_with_refresh(|observed| async move {
        let original = seat_member_account(config, &config.admin_account_id)?;
        let refreshed = codex_account::force_refresh_managed_account_after_observed(
            &config.admin_account_id,
            observed,
            "premium-seat-admin-read-401",
        )
        .await
        .map_err(|_| "管理员只读查询返回 401，凭据刷新失败；请重新授权管理员账号")?;
        if refreshed.account_id != original.account_id || refreshed.user_id != original.user_id {
            return Err("刷新后管理员身份发生变化，已停止成员查询".into());
        }
        seat_admin_api_for_account(config, &refreshed).await
    })
    .await
}

async fn seat_read_snapshot(config: &seat::Config) -> Result<seat::http::Snapshot, String> {
    let mut api = seat_admin_api(config).await?;
    seat_admin_snapshot(config, &mut api)
        .await
        .map_err(Into::into)
}

fn seat_local_holder(
    config: &seat::Config,
    collection: &CodexLocalAccessCollection,
    members: &[seat::Member],
    ids: &[String],
) -> Result<String, String> {
    let admin = seat_team_member_account(config, &config.admin_account_id)?;
    if !members.iter().any(|m| {
        Some(m.id.as_str()) == admin.user_id.as_deref()
            && m.eligible()
            && matches!(
                m.role.as_str(),
                "account-owner" | "account-admin" | "owner" | "admin"
            )
    }) {
        return Err("管理员身份未匹配工作区的有效 Owner/Admin 成员".into());
    }
    let key = collection
        .api_keys
        .iter()
        .find(|key| key.id == config.api_key_id && key.enabled)
        .ok_or("选中的 API Key 不存在或已禁用")?;
    let pool_user_ids = native_scoped_account_ids(collection, Some(key))
        .iter()
        .filter_map(|id| codex_account::load_account(id))
        .filter(|account| account.account_id.as_deref() == Some(config.workspace_id.as_str()))
        .filter_map(|account| account.user_id)
        .collect::<Vec<_>>();
    let premium = seat::pool_premium_holder(members, &pool_user_ids)?;
    let mut holder = None;
    for id in ids {
        let account = seat_team_member_account(config, id)?;
        let Some(member) = members
            .iter()
            .find(|m| Some(m.id.as_str()) == account.user_id.as_deref())
        else {
            if config.use_api_key_pool {
                continue;
            }
            return Err("本地成员 ID 与工作区成员列表不匹配".into());
        };
        if member.id == premium.id && member.eligible() {
            holder = Some(id.clone());
        }
    }
    holder.ok_or_else(|| "当前高级席位成员未包含在配置的授权账号池中".into())
}

async fn seat_fresh_quota(
    config: &seat::Config,
    id: &str,
) -> Result<(seat::QuotaEvidence, Option<i64>), seat::QuotaReadError> {
    let first = seat_fresh_quota_once(config, id).await;
    if first.as_ref().err().is_some_and(seat::QuotaReadError::is_concurrent_update) {
        return seat_fresh_quota_once(config, id).await;
    }
    first
}

async fn seat_fresh_quota_once(
    config: &seat::Config,
    id: &str,
) -> Result<(seat::QuotaEvidence, Option<i64>), seat::QuotaReadError> {
    let original = seat_confirm_team_member(config, id).await?;
    let mut account = timeout(
        Duration::from_secs(30),
        codex_account::prepare_account_for_quota_query(id),
    )
    .await
    .map_err(|_| seat::QuotaReadError::temporary("成员授权准备超时"))?
    .map_err(|error| {
        let current = codex_account::load_account(id);
        seat_quota_preparation_error(
            &original,
            current.as_ref(),
            &error,
            &crate::modules::config::get_user_config().language,
        )
    })?;
    if account.account_id != original.account_id || account.user_id != original.user_id {
        return Err("成员身份在刷新授权时发生变化".into());
    }
    seat_require_team_identity(&account)?;
    if !native_eligible(&account) || account.is_api_key_auth() || account.is_agent_identity_auth() {
        return Err("成员授权当前无法用于原生模型请求".into());
    }
    let started = Instant::now();
    let first = timeout(Duration::from_secs(30), codex_quota::fetch_quota(&account))
        .await
        .map_err(|_| seat::QuotaReadError::temporary("实时额度查询超时"))?;
    let result = match first {
        Ok(result) => result,
        Err(error) if seat::expired_member_access_token(&error) => {
            account = seat_refresh_member_access(config, id, account.token_generation).await?;
            timeout(Duration::from_secs(30), codex_quota::fetch_quota(&account))
                .await
                .map_err(|_| seat::QuotaReadError::temporary("刷新成员凭据后额度查询超时"))?
                .map_err(|error| seat::QuotaReadError::from_fetch(&error))?
        }
        Err(error) => return Err(seat::QuotaReadError::from_fetch(&error)),
    };
    // fetch_quota rejects conflicting response identities. Also verify the OAuth
    // principal against the expected member before accepting absent response IDs.
    let claims = account
        .tokens
        .access_token
        .split('.')
        .nth(1)
        .and_then(|p| general_purpose::URL_SAFE_NO_PAD.decode(p).ok())
        .and_then(|p| serde_json::from_slice::<Value>(&p).ok())
        .ok_or("无法核对成员令牌身份")?;
    let auth = claims
        .get("https://api.openai.com/auth")
        .ok_or("令牌缺少工作区身份")?;
    if auth.get("chatgpt_account_id").and_then(Value::as_str) != Some(config.workspace_id.as_str())
        || auth.get("chatgpt_user_id").and_then(Value::as_str) != account.user_id.as_deref()
    {
        return Err("成员令牌与工作区身份不一致".into());
    }
    let evidence = seat_live_quota_evidence(
        result.plan_type.as_deref(),
        result.quota.raw_data.as_ref(),
        seat_now(),
    )?;
    if evidence.0 == seat::QuotaEvidence::Unknown {
        // An incomplete read must not erase the last known plan/window and
        // indirectly invalidate a holder that is still serving requests.
        return Ok(evidence);
    }
    let current = codex_account::save_refreshed_quota(&account, result.quota, result.plan_type, started)
        .map_err(|error| seat_quota_commit_error(&account, codex_account::load_account(id).as_ref(), &error))?;
    // A quota refresh can change the plan, and concurrent metadata refreshes can
    // identify a personal workspace. Never publish from the older local hint.
    seat_require_team_identity(&current)?;
    Ok(evidence)
}

fn seat_quota_commit_error(original: &CodexAccount, current: Option<&CodexAccount>, error: &str) -> seat::QuotaReadError {
    if error == "CODEX_STALE_QUOTA_REQUEST" && current.is_some_and(|current|
        current.account_id == original.account_id && current.user_id == original.user_id
            && current.organization_id == original.organization_id
            && seat_require_team_identity(current).is_ok() && native_eligible(current)
            && !current.is_api_key_auth() && !current.is_agent_identity_auth() && !current.is_web_session_auth()) {
        seat::QuotaReadError::concurrent_update()
    } else {
        "额度查询期间成员授权或身份发生变化，请重新核对".into()
    }
}

fn seat_live_quota_evidence(
    plan: Option<&str>,
    raw: Option<&Value>,
    now: i64,
) -> Result<(seat::QuotaEvidence, Option<i64>), seat::QuotaReadError> {
    match plan.map(str::trim).filter(|plan| !plan.is_empty()) {
        Some(plan) if plan.eq_ignore_ascii_case("free") => Err("实时套餐已不具备工作区权益".into()),
        Some(_) => Ok(raw.map_or((seat::QuotaEvidence::Unknown, None), |raw| {
            seat::quota_evidence(raw, now)
        })),
        None => Ok((seat::QuotaEvidence::Unknown, None)),
    }
}

fn seat_quota_preparation_error(
    original: &CodexAccount,
    current: Option<&CodexAccount>,
    error: &str,
    language: &str,
) -> seat::QuotaReadError {
    let eligible = current.is_some_and(|current| {
        current.account_id == original.account_id
            && current.user_id == original.user_id
            && !current.is_api_key_auth()
            && !current.is_agent_identity_auth()
            && seat_require_team_identity(current).is_ok()
            && native_eligible(current)
    });
    // Token Authority wraps its local OAuth diagnostic in the selected locale.
    // Unwrap that exact template rather than searching arbitrary error bodies.
    let template = crate::modules::i18n::translate(
        language,
        "codex.authError.refreshFailed",
        &[("error", "\0")],
    );
    let diagnostic = template
        .split_once('\0')
        .and_then(|(prefix, suffix)| error.strip_prefix(prefix)?.strip_suffix(suffix))
        .unwrap_or(error);
    let temporary = diagnostic.starts_with("Token 刷新请求失败: ")
        || diagnostic.starts_with("读取响应失败: ")
        || diagnostic.starts_with("采集 Codex 额度运行态失败: ")
        || diagnostic
            .strip_prefix("Token 刷新失败: status=")
            .and_then(|tail| tail.split(|ch: char| !ch.is_ascii_digit()).next())
            .and_then(|status| status.parse::<u16>().ok())
            .is_some_and(|status| matches!(status, 408 | 429 | 500..=599));
    if eligible && temporary {
        seat::QuotaReadError::temporary("成员授权准备暂时失败，请按需手动核对")
    } else {
        "成员授权不可用或身份已变化，请重新核对".into()
    }
}

async fn seat_refresh_member_access(
    config: &seat::Config,
    id: &str,
    observed: u64,
) -> Result<CodexAccount, String> {
    let original = seat_member_account(config, id)?;
    let refreshed = codex_account::force_refresh_managed_account_after_observed(
        id,
        observed,
        "premium-seat-member-token-expired",
    )
    .await
    .map_err(|_| format!("成员 {} 的凭据已过期且刷新失败，请重新授权", original.email))?;
    if refreshed.account_id != original.account_id || refreshed.user_id != original.user_id {
        return Err("刷新后成员身份发生变化，已停止席位验证".into());
    }
    Ok(refreshed)
}

async fn seat_recover_pending_members(
    config: &seat::Config,
    state: &seat::State,
) -> Result<(), String> {
    if state.paused || !state.pending() {
        return Ok(());
    }
    let op = state.operation.as_ref().ok_or("席位操作缺失")?;
    let collection = seat_collection(config).await?;
    let key = collection
        .api_keys
        .iter()
        .find(|key| key.id == config.api_key_id && key.enabled)
        .ok_or("API Key 已改变")?;
    let pool = native_scoped_account_ids(&collection, Some(key));
    for (id, user) in [
        (&op.source_account_id, &op.source_user_id),
        (&op.target_account_id, &op.target_user_id),
    ] {
        if !pool.contains(id)
            || (!config.use_api_key_pool && !config.member_account_ids.contains(id))
        {
            return Err("来源或目标成员已离开授权账号池，不能刷新或恢复验证".into());
        }
        let account = seat_member_account(config, id)?;
        if account.user_id.as_deref() != Some(user.as_str()) {
            return Err("操作期间成员身份已改变，不能恢复验证".into());
        }
        if account.quota_error.as_ref().is_some_and(|error| {
            error.code.as_deref() == Some("token_expired")
                && codex_account::account_has_remote_api_auth_rejection(&account)
        }) {
            seat_require_team_identity(&account)?;
            let refreshed =
                seat_refresh_member_access(config, id, account.token_generation).await?;
            let refreshed = seat_confirm_team_profile(refreshed).await?;
            let started = Instant::now();
            let result = timeout(
                Duration::from_secs(30),
                codex_quota::fetch_quota(&refreshed),
            )
            .await
            .map_err(|_| "恢复成员授权后的额度核对超时")?
            .map_err(|_| "成员凭据已刷新，但额度核对仍失败；请重新授权")?;
            let current = codex_account::save_refreshed_quota(
                &refreshed,
                result.quota,
                result.plan_type,
                started,
            )
            .map_err(|_| "恢复授权期间成员身份发生变化，请重新核对")?;
            seat_require_team_identity(&current)?;
        }
    }
    Ok(())
}

async fn seat_business_probe(config: &seat::Config, id: &str) -> Result<(), String> {
    let collection = seat_collection(config).await?;
    if !seat_candidate_ids(config, &collection)?
        .iter()
        .any(|candidate| candidate == id)
    {
        return Err("探测目标已离开有效账号池".into());
    }
    let key = collection
        .api_keys
        .iter()
        .find(|k| k.id == config.api_key_id)
        .ok_or("API Key 已改变")?;
    let account = seat_member_account(config, id)?;
    let model = seat_probe_model(config, &collection, key, &account)?;
    let body = serde_json::to_vec(&json!({"model":model,"input":"Reply OK.","max_output_tokens":128,"stream":false,"store":false}))
        .map_err(|_| "无法创建验证请求")?;
    let response = send_internal_api_service_request(
        id,
        "/v1/responses",
        &HashMap::new(),
        &body,
        Duration::from_secs(45),
    )
    .await
    .map_err(|_| "目标成员定向探测连接失败")?;
    if !response.status().is_success() {
        return Err(format!(
            "目标成员定向探测失败（HTTP {}）",
            response.status().as_u16()
        ));
    }
    let result: Value = response
        .json()
        .await
        .map_err(|_| "目标成员探测响应不完整")?;
    if result.get("status").and_then(Value::as_str) != Some("completed")
        || result.get("error").is_some_and(|v| !v.is_null())
        || result
            .get("output")
            .and_then(Value::as_array)
            .is_none_or(|o| o.is_empty())
    {
        return Err("目标成员探测没有返回完整成功响应".into());
    }
    Ok(())
}

/// Preview never changes a seat or publishes routing, even when supplied enabled=true.
pub async fn check_premium_seat_rotation(config: seat::Config) -> Result<seat::State, String> {
    config.validate()?;
    seat_confirm_team_member(&config, &config.admin_account_id).await?;
    let collection = seat_collection(&config).await?;
    let ids = seat_candidate_ids(&config, &collection)?;
    if ids.len() < 2 {
        return Err("当前 Key 的有效池内至少需要两个同工作区、具备模型权限的 OAuth 成员".into());
    }
    let (members, _) = seat_read_snapshot(&config).await?;
    let remote_eligible = ids
        .iter()
        .filter(|id| {
            seat_member_account(&config, id)
                .ok()
                .is_some_and(|account| {
                    members.iter().any(|member| {
                        Some(member.id.as_str()) == account.user_id.as_deref() && member.eligible()
                    })
                })
        })
        .count();
    if remote_eligible < 2 {
        return Err("账号池内至少需要两个远端席位状态正常的同工作区成员".into());
    }
    let holder = seat_local_holder(&config, &collection, &members, &ids)?;
    let mut state = get_premium_seat_rotation()?;
    state.holder_account_id = Some(holder);
    state.message =
        Some("只读核对通过；未调换席位，未发布路由。启用后仍需额度与定向探测验证。".into());
    Ok(state)
}

pub async fn configure_premium_seat_rotation(config: seat::Config) -> Result<seat::State, String> {
    config.validate()?;
    if config.enabled {
        check_premium_seat_rotation(config.clone()).await?;
    }
    let dir = seat_dir()?;
    let _lock = seat::coordinator_lock(&dir)?;
    let mut state = seat::load(&dir)?;
    if state.pending() {
        return Err("存在未核对的席位操作，请先暂停并重新核对；不能覆盖操作记录".into());
    }
    if state
        .config
        .as_ref()
        .is_some_and(|old| old.workspace_id != config.workspace_id)
    {
        state.exhausted_until.clear();
    }
    state.config = Some(config);
    state.revision += 1;
    state.phase = seat::Phase::Idle;
    state.holder_account_id = None;
    state.holder_user_id = None;
    state.validated_at = None;
    state.paused = false;
    state.message = None;
    state.next_check_at = None;
    // Keep the last operation and exhausted windows for audit/deduplication.
    seat::save(&dir, &state)?;
    if seat_pause_path(&dir).exists() {
        fs::remove_file(seat_pause_path(&dir)).map_err(|_| "无法清除暂停标记")?;
    }
    if state.config.as_ref().is_some_and(|config| config.enabled) {
        run_premium_seat_attempt(&dir, &mut state).await?;
    }
    Ok(state)
}

pub async fn control_premium_seat_rotation(
    action: &str,
    target_account_id: Option<&str>,
    confirmation: Option<&seat::ForceSwitchConfirmation>,
) -> Result<seat::State, String> {
    let forced_request = if action == "force_next" {
        Some((target_account_id.filter(|target| !target.trim().is_empty())
            .ok_or("强制切换需要明确指定目标成员")?,
            confirmation.ok_or("强制切换需要确认来源成员与配置")?))
    } else {
        if target_account_id.is_some() || confirmation.is_some() {
            return Err("仅强制切换可以指定目标成员与确认状态".into());
        }
        None
    };
    let dir = seat_dir()?;
    if matches!(action, "next" | "force_next") {
        let _lock = seat::coordinator_lock(&dir)?;
        let mut state = seat::load(&dir)?;
        let config = state.config.clone().ok_or("请先保存席位调换配置")?;
        if forced_request.is_none() {
            seat::worker::check_manual_next(&dir, &config, &state, seat_now())?;
            if !seat_rotation_selected(&seat_collection(&config).await?) {
                return Err("请先保存「高级席位自动调换」转发策略".into());
            }
        }
        let backend = PremiumSeatBackend {
            config: &config,
            api: tokio::sync::Mutex::new(None),
            refresh_admin: true,
            forced: forced_request.is_some(),
        };
        let result = match forced_request {
            Some((target, confirmation)) => seat::worker::switch_next_forced(&dir, &config, &mut state, &backend, target, confirmation).await,
            None => seat::worker::switch_next(&dir, &config, &mut state, &backend).await,
        };
        if seat_pause_path(&dir).exists() {
            state.paused = true;
        }
        if let Err(error) = seat::save(&dir, &state) {
            let _ = write_string_atomic(&seat_pause_path(&dir), "state_write_failed");
            return Err(error);
        }
        result?;
        return Ok(state);
    }
    if action == "pause" {
        // Separate persistent stop flag can be set while a worker owns its lock.
        if fs::read_to_string(seat_pause_path(&dir)).ok().as_deref() != Some("state_write_failed") {
            write_string_atomic(&seat_pause_path(&dir), &format!("paused:{}", uuid::Uuid::new_v4()))?;
        }
        if let Ok(_lock) = seat::coordinator_lock(&dir) {
            let mut state = seat::load(&dir)?;
            state.paused = true;
            state.next_check_at = None;
            state.message = Some("已暂停新的席位调换；未决操作请手动核对".into());
            seat::save(&dir, &state)?;
            return Ok(state);
        }
        let mut state = seat::load(&dir)?;
        state.paused = true;
        state.next_check_at = None;
        state.message = Some("已请求暂停；已提交的调换无法撤销，请手动核对实际结果".into());
        return Ok(state);
    }
    if !matches!(action, "resume" | "resolve_unapplied") {
        return Err("未知席位控制操作".into());
    }
    let _lock = seat::coordinator_lock(&dir)?;
    let mut state = seat::load(&dir)?;
    if action == "resolve_unapplied" {
        let config = state.config.as_ref().ok_or("尚未配置席位调换")?;
        let op = state
            .operation
            .as_ref()
            .filter(|_| state.pending())
            .ok_or("没有未决操作")?;
        if op
            .submitted_at
            .is_some_and(|at| seat_now() - at < seat::VERIFY_TIMEOUT_SECS)
        {
            return Err(format!(
                "提交后至少等待 {} 秒再确认未执行结果",
                seat::VERIFY_TIMEOUT_SECS
            ));
        }
        let (members, counts) = seat_read_snapshot(config).await?;
        if seat::reconcile(op, &members, &counts) != seat::Pair::Before {
            return Err("远端并非原席位分配，不能标记为未执行".into());
        }
        state
            .operation
            .as_mut()
            .ok_or("操作缺失")?
            .resolved_without_swap = true;
        state.attention("已核对远端仍为原分配，并确认结束未执行操作；可修改配置或手动恢复");
        seat::save(&dir, &state)?;
        return Ok(state);
    }
    let config = state.config.clone().ok_or("尚未配置席位调换")?;
    let resume_check = if config.enabled || state.pending() {
        check_premium_seat_rotation(config.clone())
            .await
            .map(|_| ())
    } else {
        Err("请先保存并启用席位调换配置".into())
    };
    if let Err(error) = resume_check {
        state.attention(error.clone());
        if state.pending() {
            // Losing eligibility must not strand an already-submitted operation.
            // A paused step may read its remote result, never probe or swap again.
            if let Err(reconcile_error) = premium_seat_step(&dir, &config, &mut state).await {
                state.attention(format!("{error}；未决操作只读核对失败：{reconcile_error}"));
            }
            seat::save(&dir, &state)?;
            return Ok(state);
        }
        seat::save(&dir, &state)?;
        return Err(error);
    }
    state.paused = false;
    state.revision += 1;
    state.message = None;
    state.validated_at = None;
    state.next_check_at = None;
    if let Some(op) = state
        .operation
        .as_mut()
        .filter(|o| o.verified_at.is_none() && !o.resolved_without_swap)
    {
        // Explicit resume authorizes one fresh probe, but NEVER another swap POST.
        op.probe_started = false;
    } else {
        state.holder_account_id = None;
        state.holder_user_id = None;
        state.phase = seat::Phase::Idle;
    }
    seat::save(&dir, &state)?;
    if seat_pause_path(&dir).exists() {
        fs::remove_file(seat_pause_path(&dir)).map_err(|_| "无法恢复席位任务")?;
    }
    run_premium_seat_attempt(&dir, &mut state).await?;
    Ok(state)
}

fn premium_seat_request_exhausted(report: &native_contract::RequestReport) -> bool {
    !report.success
        && report.caller.id != NATIVE_INTERNAL_CALLER
        && report.official_registration_id.is_none()
        && seat::worker::is_exhaustion_error(
            report.status,
            report
                .upstream_error_code
                .as_deref()
                .or(report.error.as_deref()),
        )
        && !native_is_reserve_model(&report.upstream_model)
        && !report
            .diagnostics
            .as_ref()
            .is_some_and(|context| context.upstream_request_scoped)
}

fn note_premium_seat_request(report: &native_contract::RequestReport) {
    if report.caller.id == NATIVE_INTERNAL_CALLER || report.official_registration_id.is_some() {
        return;
    }
    let started_at_ms = report
        .diagnostics
        .as_ref()
        .map(|context| context.started_at_ms)
        .filter(|at| *at > 0)
        .unwrap_or_else(|| {
            now_ms().saturating_sub(report.elapsed.as_millis().min(i64::MAX as u128) as i64)
        });
    let gate = SEAT_REQUEST_CHECK_GATE.get_or_init(Default::default);
    if report.success {
        if let Ok(mut gate) = gate.lock() {
            gate.succeeded(&report.caller.id, &report.account_id, started_at_ms);
        }
        return;
    }
    if !premium_seat_request_exhausted(report) {
        return;
    }
    let key = report.caller.id.clone();
    let account = report.account_id.clone();
    let status = report.status;
    let code = report
        .upstream_error_code
        .clone()
        .or_else(|| report.error.clone());
    tauri::async_runtime::spawn(async move {
        premium_seat_request_failed(&key, &account, status, code.as_deref(), started_at_ms).await;
    });
}

async fn premium_seat_request_failed(
    key: &str,
    account: &str,
    status: u16,
    code: Option<&str>,
    started_at_ms: i64,
) -> bool {
    let Ok(dir) = seat_dir() else {
        return false;
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(300);
    let _lock = loop {
        match seat::coordinator_lock(&dir) {
            Ok(lock) => break lock,
            Err(_) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            Err(_) => return false,
        }
    };
    let Ok(mut state) = seat::load(&dir) else {
        return false;
    };
    let Some(config) = state.config.as_ref() else {
        return false;
    };
    if !seat_collection(config).await.is_ok_and(|collection| seat_rotation_selected(&collection)) {
        return false;
    }
    if state.config.as_ref().is_some_and(|config| config.enabled && config.api_key_id == key)
        && state.holder_account_id.as_deref().is_some_and(|holder| holder != account && state.allows(Some(key), holder, false, seat_now()))
    {
        return true;
    }
    if seat_pause_path(&dir).exists() {
        return false;
    }
    let claimed = SEAT_REQUEST_CHECK_GATE
        .get_or_init(Default::default)
        .lock()
        .is_ok_and(|mut gate| gate.claim(&state, key, account, status, code, started_at_ms));
    if !claimed {
        return false;
    }
    if let Err(error) = run_premium_seat_attempt(&dir, &mut state).await {
        logger::log_warn(&format!("请求触发的高级席位核对失败：{error}"));
    }
    state.holder_account_id.as_deref().is_some_and(|holder|
        holder != account && state.allows(Some(key), holder, false, seat_now()))
}

async fn run_premium_seat_attempt(dir: &Path, state: &mut seat::State) -> Result<(), String> {
    let config = state.config.clone().ok_or("尚未配置席位调换")?;
    let previous_status = (state.phase.clone(), state.paused, state.message.clone());
    let result = premium_seat_step(dir, &config, state).await;
    if let Err(error) = result {
        state.attention(error);
    }
    state.next_check_at = None;
    if seat_pause_path(dir).exists() {
        state.paused = true;
    }
    if previous_status != (state.phase.clone(), state.paused, state.message.clone()) {
        let diagnostic = format!(
            "高级席位任务状态变化: phase={:?}, paused={}, message={}",
            state.phase,
            state.paused,
            state.message.as_deref().unwrap_or("-")
        );
        if state.paused {
            logger::log_warn(&diagnostic);
        } else {
            logger::log_info(&diagnostic);
        }
    }
    if let Err(error) = seat::save(dir, state) {
        // Do not keep an earlier publication alive after a failed state commit.
        match write_string_atomic(&seat_pause_path(dir), "state_write_failed") {
            Ok(()) => logger::log_warn(&format!(
                "高级席位任务状态写入失败，已设置暂停标记: {error}"
            )),
            Err(pause_error) => logger::log_warn(&format!(
                "高级席位任务状态与暂停标记均写入失败: state_error={error}, pause_error={pause_error}"
            )),
        }
        return Err(error);
    }
    Ok(())
}

struct PremiumSeatBackend<'a> {
    config: &'a seat::Config,
    api: tokio::sync::Mutex<Option<seat::http::AdminApi>>,
    refresh_admin: bool,
    forced: bool,
}

impl seat::worker::Backend for PremiumSeatBackend<'_> {
    fn now(&self) -> i64 {
        seat_now()
    }
    fn member(&self, id: &str) -> Result<String, String> {
        seat_member_account(self.config, id)?
            .user_id
            .ok_or_else(|| "成员身份缺失".into())
    }
    async fn holder(&self, members: &[seat::Member]) -> Result<String, String> {
        let collection = seat_collection(self.config).await?;
        let ids = seat_candidate_ids(self.config, &collection)?;
        seat_local_holder(self.config, &collection, members, &ids)
    }
    async fn candidates(&self) -> Result<Vec<String>, String> {
        let collection = seat_collection(self.config).await?;
        seat_candidate_ids(self.config, &collection)
    }
    async fn check_scope(&self) -> Result<(), String> {
        seat_confirm_team_member(self.config, &self.config.admin_account_id).await?;
        let collection = seat_collection(self.config).await?;
        seat_candidate_ids(self.config, &collection).map(|_| ())
    }
    async fn check_rotation_policy(&self) -> Result<(), String> {
        if seat_rotation_selected(&seat_collection(self.config).await?) {
            Ok(())
        } else {
            Err("转发策略已切换，已停止新的席位提交".into())
        }
    }
    async fn check_holder_scope(&self, id: &str) -> Result<(), String> {
        let collection = seat_collection(self.config).await?;
        seat_check_holder_scope(self.config, &collection, id)
    }
    async fn snapshot(&self) -> Result<seat::http::Snapshot, seat::http::AdminError> {
        let mut guard = self.api.lock().await;
        if guard.is_none() {
            // Prepare inside the typed read path so temporary preparation
            // failures receive the same retry policy as member queries.
            *guard = Some(seat_admin_api(self.config).await?);
        }
        let api = guard.as_mut().ok_or("管理员网络连接缺失")?;
        if self.refresh_admin {
            seat_admin_snapshot(self.config, api).await
        } else {
            // Failed authorization and pending operations do not refresh again
            // on every paused tick. Explicit resume permits another attempt.
            api.snapshot().await
        }
    }
    async fn quota(
        &self,
        id: &str,
    ) -> Result<(seat::QuotaEvidence, Option<i64>), seat::QuotaReadError> {
        seat_fresh_quota(self.config, id).await
    }
    async fn target_quota(
        &self,
        id: &str,
        remaining: Duration,
        pause: &seat::worker::PauseGuard,
    ) -> Result<(seat::QuotaEvidence, Option<i64>), seat::QuotaReadError> {
        let deadline = tokio::time::Instant::now() + remaining;
        loop {
            if pause.requested(&seat_dir()?) {
                return Ok((seat::QuotaEvidence::Unknown, None));
            }
            let result = seat_fresh_quota(self.config, id).await;
            match result {
                Ok((seat::QuotaEvidence::Available, reset)) => return Ok((seat::QuotaEvidence::Available, reset)),
                Err(error) if !error.retryable() => return Err(error),
                _ if tokio::time::Instant::now() >= deadline => return Ok((seat::QuotaEvidence::Unknown, None)),
                _ => tokio::time::sleep(Duration::from_secs(3).min(deadline.saturating_duration_since(tokio::time::Instant::now()))).await,
            }
        }
    }
    async fn probe(&self, id: &str) -> Result<(), String> {
        seat_business_probe(self.config, id).await
    }
    async fn swap(&self, op: &seat::Operation) -> Result<(), String> {
        if self.forced {
            let members = self.candidates().await?;
            if !members.contains(&op.source_account_id) || !members.contains(&op.target_account_id) {
                return Err("确认的来源或目标成员已离开有效账号池".into());
            }
        } else {
            self.check_rotation_policy().await?;
        }
        // Re-read both confirmed identities at the final mutation boundary.
        seat_team_member_account(self.config, &self.config.admin_account_id)?;
        for (id, user) in [
            (&op.source_account_id, &op.source_user_id),
            (&op.target_account_id, &op.target_user_id),
        ] {
            let account = seat_team_member_account(self.config, id)?;
            if account.user_id.as_ref() != Some(user) || !native_eligible(&account) {
                return Err("确认的席位成员身份或授权已变化".into());
            }
        }
        self.api
            .lock()
            .await
            .as_ref()
            .ok_or("管理员网络连接缺失")?
            .swap(op)
            .await
    }
}

async fn premium_seat_step(
    dir: &Path,
    config: &seat::Config,
    state: &mut seat::State,
) -> Result<(), String> {
    if let Some(op) = state.operation.as_ref().filter(|_| state.pending()) {
        let team_scope = [
            config.admin_account_id.as_str(),
            op.source_account_id.as_str(),
            op.target_account_id.as_str(),
        ]
        .iter()
        .try_for_each(|id| seat_team_member_account(config, id).map(|_| ()));
        if let Err(error) = team_scope {
            // Preserve read-only reconciliation, but do not refresh/probe members
            // or publish routing after their team eligibility has disappeared.
            state.attention(error);
        }
    }
    seat_recover_pending_members(config, state).await?;
    let backend = PremiumSeatBackend {
        config,
        api: tokio::sync::Mutex::new(None),
        refresh_admin: seat::worker::can_refresh_admin(state),
        forced: false,
    };
    seat::worker::step(dir, config, state, &backend).await
}

fn seat_route_allows(
    state: &seat::State,
    key: Option<&str>,
    account: &str,
    internal: bool,
) -> bool {
    state.allows(key, account, internal, seat_now())
}

// Only local OAuth credentials consume the rotating workspace seat. Independent
// API/official grants keep their model permissions even on the same client key.
fn seat_account_uses_rotation(account: &CodexAccount) -> bool {
    !account.is_api_key_auth()
        && !account.is_agent_identity_auth()
        && !native_is_chatgpt_plan_account(account)
}

fn seat_account_route_allows(
    state: &seat::State,
    key: Option<&str>,
    account: &CodexAccount,
    internal: bool,
) -> bool {
    // Preserve the pending source/target barrier across keys and grant types.
    seat_route_allows(
        state,
        if seat_account_uses_rotation(account) {
            key
        } else {
            None
        },
        &account.id,
        internal,
    )
}

// Called only after model, key scope and account eligibility have been matched.
fn seat_filter_model_accounts(
    state: &seat::State,
    key: Option<&str>,
    internal: bool,
    preferred: Option<&str>,
    accounts: &mut Vec<CodexAccount>,
) -> Result<(), native_contract::ServiceError> {
    if accounts.iter().any(|account| {
        preferred == Some(account.id.as_str())
            && !seat_account_route_allows(state, key, account, internal)
    }) {
        return Err(native_error(409, "seat_rotation_continuation_unavailable", "The original account is unavailable after a seat change; start a new conversation or wait for its recovery"));
    }
    if !accounts.is_empty()
        && accounts.iter().all(seat_account_uses_rotation)
        && state.routing_unverified(key, internal, seat_now())
    {
        return Err(native_error(
            503,
            "premium_seat_not_verified",
            &format!(
                "Premium seat routing is not verified: {}",
                state
                    .message
                    .as_deref()
                    .unwrap_or("waiting for member, seat and quota verification"),
            ),
        ));
    }
    accounts.retain(|account| seat_account_route_allows(state, key, account, internal));
    Ok(())
}

fn seat_validate_prepared_route(
    collection: &CodexLocalAccessCollection,
    account: &CodexAccount,
    key: Option<&str>,
    internal: bool,
) -> Result<(), native_contract::ServiceError> {
    let (_, state) = seat_routing_state(collection, internal)?;
    let managed = seat_account_uses_rotation(account)
        && !internal
        && state
            .config
            .as_ref()
            .is_some_and(|c| c.enabled && key == Some(c.api_key_id.as_str()));
    if !seat_account_route_allows(&state, key, account, internal)
        || (managed
            && (account.is_api_key_auth()
                || account.is_agent_identity_auth()
                || seat_require_team_identity(account).is_err()
                || !native_eligible(account)
                || state.holder_user_id != account.user_id
                || state.config.as_ref().map(|c| c.workspace_id.as_str())
                    != account.account_id.as_deref()))
    {
        return Err(native_error(
            503,
            "premium_seat_not_verified",
            "Seat holder or authorization changed during route preparation",
        ));
    }
    // The administrator is needed to verify or change seats, not to use an
    // already verified holder. Its credentials must not gate normal requests.
    Ok(())
}

#[cfg(test)]
#[path = "codex_local_access_seat_route_tests.rs"]
mod seat_route_tests;

fn seat_routing_state(
    collection: &CodexLocalAccessCollection,
    internal: bool,
) -> Result<(PathBuf, seat::State), native_contract::ServiceError> {
    let dir = seat_dir().map_err(|_| {
        native_error(
            503,
            "seat_state_unavailable",
            "Seat coordination storage is unavailable",
        )
    })?;
    if fs::read_to_string(seat_pause_path(&dir)).ok().as_deref() == Some("state_write_failed") {
        return Err(native_error(
            503,
            "seat_state_unavailable",
            "Seat state commit failed; reconcile before resuming",
        ));
    }
    let state = seat::load(&dir).map_err(|_| {
        native_error(
            503,
            "seat_state_unavailable",
            "Seat coordination state is invalid; reconcile before routing",
        )
    })?;
    // Reuse the state already read for admission; observing successful requests
    // needs no extra disk access and unrelated keys cannot overwrite evidence.
    if let Ok(mut gate) = SEAT_REQUEST_CHECK_GATE.get_or_init(Default::default).lock() {
        gate.synchronize(&state);
    }
    Ok((dir, seat_state_for_policy(collection, state, internal)?))
}

fn seat_native_lease(
    collection: &CodexLocalAccessCollection,
    account: &CodexAccount,
    key: Option<&str>,
    internal: bool,
    permit: Option<Arc<dyn Send + Sync>>,
) -> Result<Option<Arc<dyn Send + Sync>>, native_contract::ServiceError> {
    if account.is_api_key_auth()
        || account.is_agent_identity_auth()
        || native_is_chatgpt_plan_account(account)
    {
        return Ok(permit);
    }
    let (dir, _) = seat_routing_state(collection, internal)?;
    let lease = seat::admit(&dir, &account.id, permit).map_err(|_| {
        native_error(
            503,
            "seat_rotation_in_progress",
            "Account is draining for a seat change",
        )
    })?;
    let (_, state) = seat_routing_state(collection, internal)?;
    if !seat_account_route_allows(&state, key, account, internal) {
        return Err(native_error(
            503,
            "premium_seat_not_verified",
            "No verified premium holder is available for this API key",
        ));
    }
    Ok(Some(lease))
}
