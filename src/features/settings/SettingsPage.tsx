import { useEffect, useMemo, useRef, useState } from "react";
import {
  getDiagnosticsSettings,
  getAppBuildInfo,
  getPipelineSettings,
  listLlmProfiles,
  runEnvironmentPreflight,
  saveDiagnosticsSettings,
  saveLlmProfile,
  savePipelineSettings,
  testLlmProfile,
  startChatGptLogin, getChatGptLoginState, cancelChatGptLogin, listChatGptModels, disconnectChatGpt, openChatGptUsage
} from "../../api/tauriCommands";
import type { AppBuildInfo } from "../../api/tauriCommands";
import { chooseExportDirectory } from "../../api/desktopDialogs";
import { toUserFacingError } from "../../utils/userFacingError";
import type { DiagnosticsSettings, EnvironmentPreflightReport, LlmProfilePublic, LlmTestResult, PipelineMode, LlmProtocol, LlmAuthMode } from "../../types";
import { useAppSettings } from "./appSettings";
import { ReviewOperatorSettings } from "./ReviewOperatorSettings";
import { cloudShouldBeEnabledAfterSave, describePipelineMode, normalizePipelineMode } from "./settingsLogic";

// 设置页（计划 §14 / §16.13）：默认只有模型连接、文件与发布目标，其他收进「高级设置」。
//
// 相对旧页面移除的东西：
//  - 多 Profile 管理器（普通用户只维护一个 active profile，§14.3）
//  - `forceJson` 复选框（产品逻辑固定开启，§14.2）
//  - `temperature` 输入（固定 0，除开发者模式）
//  - `enabled` 复选框（由「启用云端识别」总开关表达）
//  - 不受 gateway 支持的 Provider 选项（AnthropicCompatible / Custom，见 findings F18）
//  - 常驻的环境预检卡片堆叠（只在有错误时出一条摘要）
//  - API Key 安全存储 backend 技术文案
//
// 保存策略（§14.4）：不再每输入一个字符 700ms 自动保存并立即生效，改为显式「保存并测试」。
const LOCAL_PLACEHOLDER_PROFILE = "profile-local-placeholder";

/** gateway 只路由这两种协议（llm_gateway.rs:146），所以 UI 只给这两种。 */
const SUPPORTED_PROVIDERS = [
  { value: "OpenAiCompatible", label: "OpenAI 兼容" },
  { value: "Ollama", label: "Ollama（本地）" }
] as const;

type ProviderValue = (typeof SUPPORTED_PROVIDERS)[number]["value"];

interface ModelForm {
  protocol: LlmProtocol;
  authMode: LlmAuthMode;
  authReady: boolean;
  profileId?: string;
  name: string;
  provider: ProviderValue;
  baseUrl: string;
  model: string;
  apiKey: string;
  timeoutMs: number;
  hasApiKey: boolean;
}

function blankForm(): ModelForm {
  return {
    protocol: "chat_completions", authMode: "api_key", authReady: false,
    name: "默认模型",
    provider: "OpenAiCompatible",
    baseUrl: "https://api.openai.com/v1",
    model: "gpt-4.1",
    apiKey: "",
    timeoutMs: 240000,
    hasApiKey: false
  };
}

function toForm(profile: LlmProfilePublic): ModelForm {
  return {
    protocol: profile.protocol ?? "chat_completions", authMode: profile.authMode ?? "api_key", authReady: profile.authReady ?? false,
    profileId: profile.profileId,
    name: profile.name,
    provider: profile.provider === "Ollama" ? "Ollama" : "OpenAiCompatible",
    baseUrl: profile.baseUrl,
    model: profile.model,
    apiKey: "",
    timeoutMs: profile.timeoutMs,
    hasApiKey: profile.hasApiKey
  };
}

/** 普通用户面前的「云端识别」= 存在一个启用中的真实 profile。 */
function activeProfileOf(profiles: LlmProfilePublic[]): LlmProfilePublic | undefined {
  const real = profiles.filter((profile) => profile.profileId !== LOCAL_PLACEHOLDER_PROFILE);
  return real.find((profile) => profile.enabled) ?? real[0];
}

/** 普通用户只看到人话；机器码/路径收敛到 internalDetail（audit A7-F04）。 */
function describeSettingsError(error: unknown, fallback: string): string {
  return toUserFacingError(error, fallback).userMessage;
}

export function SettingsPage() {
  const [settings, updateSettings] = useAppSettings();
  const [profiles, setProfiles] = useState<LlmProfilePublic[]>([]);
  const [form, setForm] = useState<ModelForm>(blankForm());
  const [cloudEnabled, setCloudEnabled] = useState(false);
  const [diagnostics, setDiagnostics] = useState<DiagnosticsSettings>({ keepFullProcessArtifacts: false });
  const [pipelineMode, setPipelineMode] = useState<PipelineMode>("direct");
  const [preflight, setPreflight] = useState<EnvironmentPreflightReport | undefined>();
  const [busy, setBusy] = useState<"idle" | "saving" | "testing">("idle");
  const [testResult, setTestResult] = useState<LlmTestResult | undefined>();
  const [notice, setNotice] = useState<string | undefined>();
  const [error, setError] = useState<string | undefined>();
  const [advancedOpen, setAdvancedOpen] = useState(false);
  const [reloadTick, setReloadTick] = useState(0);
  const [buildInfo, setBuildInfo] = useState<AppBuildInfo>();
  const [loginGeneration, setLoginGeneration] = useState(0);
  const [loginAttempt, setLoginAttempt] = useState<string>();
  const [chatGptModels, setChatGptModels] = useState<Array<{ slug: string; displayName: string }>>([]);
  const mounted = useRef(true);
  useEffect(() => { mounted.current = true; return () => { mounted.current = false; }; }, []);

  useEffect(() => {
    if (!loginAttempt) return;
    let stopped = false;
    let polling = false;
    const timer = window.setInterval(async () => {
      if (polling) return;
      polling = true;
      try {
        const status = await getChatGptLoginState(loginAttempt);
        if (stopped || status.state === "pending") return;
        if (status.state === "done") {
          const list = await listLlmProfiles();
          if (stopped || !mounted.current) return;
          const connected = list.find((p) => p.profileId === status.profileId);
          setProfiles(list);
          if (connected) { setLoginGeneration((v) => v + 1); setForm(toForm(connected)); setCloudEnabled(false); }
          setNotice(connected?.authReady ? "已连接 Codex，请选择模型并保存测试。" : "未能读取 Codex 登录信息，请重新登录。");
        } else if (status.state === "failed") {
          setError(describeSettingsError(status.error, "ChatGPT 登录未完成，请重试。"));
        }
        setLoginAttempt(undefined);
      } catch (caught) { if (!stopped) { setError(describeSettingsError(caught, "查询登录状态失败。")); setLoginAttempt(undefined); } }
      finally { polling = false; }
    }, 1000);
    return () => { stopped = true; window.clearInterval(timer); };
  }, [loginAttempt]);

  useEffect(() => {
    setChatGptModels([]);
    if (form.authMode !== "chatgpt_oauth" || !form.profileId || !form.authReady) return;
    let cancelled = false;
    listChatGptModels(form.profileId).then((models) => {
      if (cancelled) return;
      setChatGptModels(models);
      setForm((current) => ({ ...current, model: models.some((m) => m.slug === current.model) ? current.model : models[0]?.slug ?? "" }));
    }).catch((caught) => { if (!cancelled) setError(describeSettingsError(caught, "获取 ChatGPT 模型失败。")); });
    return () => { cancelled = true; };
  }, [form.authMode, form.profileId, form.authReady, loginGeneration]);

  async function loginChatGpt() {
    setError(undefined); setBusy("saving");
    try {
      const attempt = await startChatGptLogin(form.authMode === "chatgpt_oauth" ? form.profileId : undefined);
      if (mounted.current) { patchForm({ profileId: attempt.profileId }); setLoginAttempt(attempt.attemptId); }
    } catch (caught) { setError(describeSettingsError(caught, "无法开始 ChatGPT 登录。")); }
    finally { setBusy("idle"); }
  }

  async function disconnectAccount() {
    if (!form.profileId) return;
    setBusy("saving"); setError(undefined);
    try {
      const result = await disconnectChatGpt(form.profileId);
      setForm((current) => ({ ...current, authReady: false }));
      setCloudEnabled(false); setChatGptModels([]);
      setProfiles(await listLlmProfiles());
      setNotice(result.revoked ? "已断开 ChatGPT 连接。" : "已清除本机 Codex 凭据，未能确认远程撤销。");
    } catch (caught) { setError(describeSettingsError(caught, "断开连接失败。")); }
    finally { setBusy("idle"); }
  }

  useEffect(() => {
    let cancelled = false;
    getAppBuildInfo().then((info) => { if (!cancelled && info?.revision) setBuildInfo(info); }).catch(() => {});
    Promise.all([
      listLlmProfiles().catch(() => [] as LlmProfilePublic[]),
      getDiagnosticsSettings().catch(() => ({ keepFullProcessArtifacts: false })),
      runEnvironmentPreflight().catch(() => undefined),
      getPipelineSettings().catch(() => undefined)
    ]).then(([profileList, diagnosticsSettings, preflightReport, pipelineSettings]) => {
      if (cancelled) return;
      setProfiles(profileList);
      setDiagnostics(diagnosticsSettings);
      setPreflight(preflightReport);
      if (pipelineSettings) setPipelineMode(normalizePipelineMode(pipelineSettings.pipelineMode));
      const active = activeProfileOf(profileList);
      setForm(active ? toForm(active) : blankForm());
      setCloudEnabled(Boolean(active?.enabled));
    });
    return () => {
      cancelled = true;
    };
  }, [reloadTick]);

  // 只有阻断项才需要出现在普通设置页（计划 §14.2 / §17.23）。
  const blockingChecks = useMemo(
    () => preflight?.checks.filter((check) => !check.ok && check.severity === "error") ?? [],
    [preflight]
  );

  function patchForm(patch: Partial<ModelForm>) {
    setForm((current) => ({ ...current, ...patch }));
    setTestResult(undefined);
    setNotice(undefined);
  }

  function profileInput(enabled: boolean, profileId = form.profileId) {
    return {
      profileId,
      name: form.name.trim() || "默认模型",
      provider: form.provider,
      protocol: form.protocol,
      authMode: form.authMode,
      baseUrl: form.baseUrl.trim(),
      model: form.model.trim(),
      // 留空表示不改动已保存的 Key。
      apiKey: form.apiKey ? form.apiKey : undefined,
      // 产品逻辑固定：温度 0、强制 JSON。不给普通用户开关。
      temperature: 0,
      timeoutMs: form.timeoutMs,
      forceJson: true,
      enabled
    };
  }

  async function saveAndTest(toggle = cloudEnabled) {
    setBusy("saving");
    setError(undefined);
    setNotice(undefined);
    setTestResult(undefined);
    try {
      const saved = await saveLlmProfile(profileInput(form.authMode === "chatgpt_oauth" ? false : toggle));
      setBusy("testing");
      const result = await testLlmProfile(saved.profileId);
      setTestResult(result);
      // 保存了一个能用的密钥 = 要用云端：自动启用，不必再单独勾一次开关。
      const enable = form.authMode === "chatgpt_oauth" ? result.ok && form.authReady : cloudShouldBeEnabledAfterSave({
        toggle,
        testOk: result.ok,
        hasKey: Boolean(form.apiKey) || form.hasApiKey,
        provider: form.provider,
        authReady: form.authReady
      });
      if (enable && (!toggle || form.authMode === "chatgpt_oauth")) {
        await saveLlmProfile({ ...profileInput(true, saved.profileId), apiKey: undefined });
      }
      setCloudEnabled(enable);
      setNotice(result.ok
        ? enable ? "已保存，连接正常，导入时会自动使用云端识别。" : "已保存，连接正常。"
        : "已保存，但连接测试未通过。");
      setReloadTick((value) => value + 1);
    } catch (caught) {
      setError(describeSettingsError(caught, "保存或连接测试失败，请稍后重试。"));
    } finally {
      setBusy("idle");
    }
  }

  async function toggleCloud(next: boolean) {
    setCloudEnabled(next);
    setNotice(undefined);
    // 勾选开关本身就要生效：已有连接时立刻保存并测试（以前只改了界面，什么都没存）。
    if (next) {
      if (form.profileId || form.apiKey) await saveAndTest(true);
      return;
    }
    if (!form.profileId) return;
    try {
      await saveLlmProfile(profileInput(false));
      setNotice("已关闭云端识别，导入只跑本地识别。");
      setReloadTick((value) => value + 1);
    } catch (caught) {
      setError(describeSettingsError(caught, "关闭云端识别失败，请稍后重试。"));
    }
  }

  async function pickDestination() {
    const picked = await chooseExportDirectory();
    if (!picked) return;
    updateSettings({ nasDestination: picked });
    setNotice("已记住发布目录，之后发布不用再选。");
  }

  async function pickSubmissionsRoot() {
    const picked = await chooseExportDirectory();
    if (!picked) return;
    updateSettings({ submissionsRoot: picked });
    setNotice("已记住作答数据目录，「数据」页将从这里导入交卷快照。");
  }

  async function changePipelineMode(next: PipelineMode) {
    setPipelineMode(next);
    try {
      const saved = await savePipelineSettings({ schemaVersion: "PipelineSettingsV1", pipelineMode: next });
      setPipelineMode(normalizePipelineMode(saved.pipelineMode));
      setNotice(next === "direct"
        ? "已切换为云端直出：之后导入的阅读卷由云端一次直出整份题稿。"
        : "已切换为旧链路：之后导入的试卷走本地首稿 + 云端候选合并。");
    } catch (caught) {
      setError(describeSettingsError(caught, "保存流水线模式失败，请稍后重试。"));
    }
  }

  async function setKeepArtifacts(next: boolean) {
    try {
      setDiagnostics(await saveDiagnosticsSettings({ keepFullProcessArtifacts: next }));
    } catch (caught) {
      setError(describeSettingsError(caught, "保存诊断设置失败，请稍后重试。"));
    }
  }

  const otherActive = profiles.find((p) => p.enabled && p.profileId !== LOCAL_PLACEHOLDER_PROFILE && p.profileId !== form.profileId);
  return (
    <section className="settings-page" data-testid="settings-page">
      <header className="settings-header">
        <h1>设置</h1>
        <p className="library-background-note">配置识别服务、NAS 发布目录和作答数据来源。</p>
      </header>

      {blockingChecks.length ? (
        <p className="settings-preflight-alert" role="alert" data-testid="settings-preflight-alert">
          运行环境有 {blockingChecks.length} 项需要处理：{blockingChecks.map((check) => check.message).join("；")}
        </p>
      ) : null}
      {error ? <p className="error-text" data-testid="settings-error">{error}</p> : null}
      {notice ? <p className="settings-notice" role="status" data-testid="settings-notice">{notice}</p> : null}

      <section className="settings-group">
        <h2>模型识别</h2>
        <label className="settings-field">连接方式
          <select data-testid="settings-auth-mode" value={form.authMode} disabled={busy !== "idle" || Boolean(loginAttempt)} onChange={(event) => {
            const mode = event.target.value as LlmAuthMode;
            const saved = activeProfileOf(profiles.filter((p) => (p.authMode ?? "api_key") === mode));
            setForm(saved ? toForm(saved) : { ...blankForm(), authMode: mode, protocol: mode === "chatgpt_oauth" ? "responses" : "chat_completions", model: mode === "chatgpt_oauth" ? "" : "gpt-4.1" });
            setCloudEnabled(Boolean(saved?.enabled)); setTestResult(undefined); setNotice(undefined); setError(undefined);
          }}>
            <option value="api_key">API Key / 本地模型</option><option value="chatgpt_oauth">ChatGPT 账号（Codex）</option>
          </select>
        </label>
        {otherActive && <p role="status">当前导入仍使用 {otherActive.name}（{otherActive.authMode === "chatgpt_oauth" ? "Codex 额度" : "API Key / 本地模型"}）。启用新连接后才会切换。</p>}
        {form.authMode === "chatgpt_oauth" ? <div data-testid="settings-chatgpt">
          <p>{profiles.find((p) => p.profileId === form.profileId)?.chatgpt?.email ?? "使用自己的 ChatGPT 账号"} · {form.authReady ? "已登录 Codex" : "尚未登录 Codex"}</p>
          <div className="button-row">
            <button data-testid="settings-chatgpt-login" disabled={busy !== "idle" || Boolean(loginAttempt)} onClick={() => void loginChatGpt()}>{form.authReady ? "重新登录 Codex" : "使用 ChatGPT 登录 Codex"}</button>
            {loginAttempt ? <button onClick={() => void cancelChatGptLogin(loginAttempt).then(() => { setLoginAttempt(undefined); setNotice("已取消登录。"); }).catch((caught) => setError(describeSettingsError(caught, "取消登录失败。")))}>取消登录</button> : null}
            {form.profileId ? <button disabled={busy !== "idle" || Boolean(loginAttempt)} onClick={() => void disconnectAccount()}>断开连接</button> : null}
            <button onClick={() => void openChatGptUsage().catch((caught) => setError(describeSettingsError(caught, "无法打开用量设置。")))}>管理用量</button>
          </div>
          {loginAttempt ? <p role="status">等待浏览器完成 ChatGPT 授权…</p> : null}
          <small>通过 Codex 登录并使用账号的 Codex 额度。浏览器可能显示 Codex CLI，授权后由 PDF2Test 发送请求。不会自动切换到 API Key 计费。</small>
        </div> : null}
        <label className="settings-toggle">
          <input
            type="checkbox"
            checked={cloudEnabled}
            disabled={busy !== "idle" || Boolean(loginAttempt) || (form.authMode === "chatgpt_oauth" && (!form.authReady || !form.model))}
            data-testid="settings-cloud-enabled"
            onChange={(event) => void toggleCloud(event.target.checked)}
          />
          <span>
            启用云端识别
            <small>开启后，导入时云端会在本地识别之后自动检查并直接修正题稿；每处修正都可以撤销，你改过的地方不会被覆盖。</small>
          </span>
        </label>

        <label className="settings-field">
          单份导入的云端 token 上限
          <input
            type="number"
            min={10_000}
            max={20_000_000}
            step={10_000}
            value={settings.cloudTokenBudget}
            data-testid="settings-cloud-token-budget"
            onChange={(event) => updateSettings({ cloudTokenBudget: Number(event.target.value) })}
          />
          <small>按输入和输出 token 合计；达到上限后停止该份试卷后续云端请求。默认 300,000，可按试卷大小调整。校核仅请求待复核范围；缓存命中与实际用量可在题目工作区查看。</small>
          {form.authMode === "chatgpt_oauth" ? <small data-testid="settings-soft-budget">ChatGPT 使用软预算：达到预算后停止后续请求，最后一次调用可能超过剩余预算。此预算不代表账号剩余额度。</small> : null}
        </label>

        <label className="settings-field">
          识别链路
          <select
            value={pipelineMode}
            data-testid="settings-pipeline-mode"
            onChange={(event) => void changePipelineMode(event.target.value as PipelineMode)}
          >
            <option value="direct">云端直出（默认）</option>
            <option value="legacy">本地优先（旧链）</option>
          </select>
          <small>{describePipelineMode(pipelineMode)}切换只影响之后导入的试卷；已在处理中的作业保持原链路。听力卷暂不走直出链。</small>
        </label>

        {form.authMode === "api_key" ? <><label className="settings-field">
          服务地址
          <input
            value={form.baseUrl}
            data-testid="settings-base-url"
            placeholder="https://api.openai.com/v1"
            onChange={(event) => patchForm({ baseUrl: event.target.value })}
          />
        </label>
        <label className="settings-field">请求协议
          <select data-testid="settings-protocol" value={form.protocol} onChange={(event) => patchForm({ protocol: event.target.value as LlmProtocol })}>
            <option value="chat_completions">Chat Completions (/chat/completions)</option><option value="responses">Responses (/responses)</option>
          </select>
        </label></> : null}

        <label className="settings-field">
          模型
          {form.authMode === "chatgpt_oauth" ? <select data-testid="settings-model" value={form.model} onChange={(event) => patchForm({ model: event.target.value })}>
            <option value="">选择账号可用模型</option>{chatGptModels.map((m) => <option key={m.slug} value={m.slug}>{m.displayName}</option>)}
          </select> : <input
            value={form.model}
            data-testid="settings-model"
            placeholder="gpt-4.1"
            onChange={(event) => patchForm({ model: event.target.value })}
          />}
        </label>

        {form.authMode === "api_key" ? <label className="settings-field">
          API Key
          <input
            type="password"
            value={form.apiKey}
            data-testid="settings-api-key"
            placeholder={form.hasApiKey ? "已保存，留空表示不修改" : "粘贴 API Key"}
            onChange={(event) => patchForm({ apiKey: event.target.value })}
          />
        </label> : null}

        <div className="button-row">
          <button
            className="primary"
            data-testid="settings-save-test"
            disabled={busy !== "idle" || Boolean(loginAttempt) || (form.authMode === "chatgpt_oauth" && (!form.authReady || !form.model))}
            onClick={() => void saveAndTest()}
          >
            {busy === "saving" ? "正在保存…" : busy === "testing" ? "正在测试连接…" : "保存并测试"}
          </button>
          {testResult ? (
            <span className={testResult.ok ? "settings-test-result ok" : "settings-test-result bad"} data-testid="settings-test-result">
              {testResult.ok ? "连接正常 · " + testResult.latencyMs + "ms" : toUserFacingError(testResult.message, "连接测试未通过。").userMessage}
            </span>
          ) : null}
        </div>
        <small>连接测试只验证一次小请求；完整文件识别还取决于响应时间、图像输入和结构化输出。</small>
        {buildInfo ? <small data-testid="app-build-info">版本 {buildInfo.version} · 构建 {buildInfo.revision}{buildInfo.dirty ? "（含本地修改）" : ""} · {new Date(buildInfo.builtAtUnix * 1000).toLocaleString("zh-CN")}</small> : null}
      </section>


      <section className="settings-group">
        <h2>发布</h2>
        <div className="settings-field-row">
          <span className="settings-field-label">
            NAS 目录
            <small className="file-name">{settings.nasDestination || "尚未选择，首次发布时会提示选择"}</small>
          </span>
          <button className="ghost small" data-testid="settings-pick-nas" onClick={() => void pickDestination()}>
            {settings.nasDestination ? "更换目录" : "选择目录"}
          </button>
        </div>
      </section>

      <section className="settings-group" data-testid="settings-submissions">
        <h2>数据</h2>
        <ReviewOperatorSettings />
        <div className="settings-field-row">
          <span className="settings-field-label">
            作答数据目录
            <small className="file-name">{settings.submissionsRoot || "尚未选择：学生端的考试作答存储目录（其中应有 snapshots/ 与 status/）"}</small>
          </span>
          <button className="ghost small" data-testid="settings-pick-submissions" onClick={() => void pickSubmissionsRoot()}>
            {settings.submissionsRoot ? "更换目录" : "选择目录"}
          </button>
        </div>
        <small>只读使用，不会修改或删除学生端数据；与上面的 NAS 发布目录分开保存。</small>
      </section>

      <section className="settings-group">
        <button
          className="settings-advanced-toggle"
          aria-expanded={advancedOpen}
          data-testid="settings-advanced-toggle"
          onClick={() => setAdvancedOpen((open) => !open)}
        >
          高级设置 {advancedOpen ? "▾" : "▸"}
        </button>

        {advancedOpen ? (
          <div className="settings-advanced" data-testid="settings-advanced">
            {form.authMode === "api_key" ? <label className="settings-field">
              服务类型
              <select
                value={form.provider}
                data-testid="settings-provider"
                onChange={(event) => patchForm({ provider: event.target.value as ProviderValue })}
              >
                {SUPPORTED_PROVIDERS.map((provider) => (
                  <option key={provider.value} value={provider.value}>{provider.label}</option>
                ))}
              </select>
              <small>只列出当前真正支持的协议；新增协议需要先有对应的请求适配器和测试。</small>
            </label> : null}

            <label className="settings-field">
              请求超时（毫秒）
              <input
                type="number"
                min={5000}
                max={600000}
                step={1000}
                value={form.timeoutMs}
                data-testid="settings-timeout"
                onChange={(event) => patchForm({ timeoutMs: Number(event.target.value) })}
              />
              <small>整份试卷识别可能超过 60 秒，建议 240,000 毫秒。超时未收到用量时会停止后续请求。</small>
            </label>


            <label className="settings-toggle">
              <input
                type="checkbox"
                checked={settings.developerMode}
                data-testid="settings-developer-mode"
                onChange={(event) => updateSettings({ developerMode: event.target.checked })}
              />
              <span>开发者模式<small>显示技术日志入口、完整环境诊断和过程文件保留开关。</small></span>
            </label>

            {settings.developerMode ? (
              <>
                <label className="settings-toggle">
                  <input
                    type="checkbox"
                    checked={diagnostics.keepFullProcessArtifacts}
                    data-testid="settings-keep-artifacts"
                    onChange={(event) => void setKeepArtifacts(event.target.checked)}
                  />
                  <span>保留完整过程文件<small>用于排查识别问题；会显著增加磁盘占用。</small></span>
                </label>

                <details className="settings-diagnostics" data-testid="settings-diagnostics">
                  <summary>
                    环境诊断
                    {preflight ? "（" + preflight.errors + " 错误 · " + preflight.warnings + " 提醒）" : "（尚未执行）"}
                  </summary>
                  {preflight ? (
                    <ul>
                      {preflight.checks.map((check) => (
                        <li key={check.name} className={check.ok ? "ok" : check.severity}>
                          <strong>{check.name}</strong>
                          <span>{check.message}</span>
                        </li>
                      ))}
                    </ul>
                  ) : (
                    <p className="empty compact">环境预检未返回结果。</p>
                  )}
                  <button className="ghost small" onClick={() => setReloadTick((value) => value + 1)}>重新检测</button>
                </details>
              </>
            ) : null}
          </div>
        ) : null}
      </section>
    </section>
  );
}
