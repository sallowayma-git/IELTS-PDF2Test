// 用户可见错误文案层（计划 §15.1 / §15.2；audit A7-F04）。
//
// 目标：普通用户界面只出现人话；后端机器码、JSON payload、文件路径等内部细节一律收敛到
// `internalDetail`，只用于开发者模式与日志，不再直接渲染。
//
// 约定：
//  - 已知机器码前缀 -> 固定的人话文案；
//  - 已经是人话（含中文）的错误串（例如结构操作抛出的中文提示）原样透传；
//  - 其余纯 ASCII 的机器串 -> 通用兜底文案，原文保留在 `internalDetail`。

export type UserErrorCategory =
  | "conflict"
  | "not_ready"
  | "not_found"
  | "validation"
  | "permission"
  | "runtime"
  | "too_large"
  | "unknown";

export interface UserFacingError {
  category: UserErrorCategory;
  /** 稳定的内部标识（机器码前缀），仅用于诊断。 */
  code?: string;
  /** 给普通用户看的文本。 */
  userMessage: string;
  /** 原始错误串（机器码 / JSON / 路径），只在开发者模式或日志中出现。 */
  internalDetail: string;
}

const CODE_PATTERN = /\b([A-Z][A-Z0-9_]{3,})\b/;
const CJK_PATTERN = /[\u4e00-\u9fff]/;
const DEFAULT_FALLBACK = "操作没有完成，请稍后重试。";

function rawMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function extractCode(raw: string): string | undefined {
  if (raw.startsWith("publish_check_failed:")) return "publish_check_failed";
  return raw.match(CODE_PATTERN)?.[1];
}

/** `publish_check_failed:{...}` 的 payload 里带有后端准备好的 blocker 文案。 */
function publishCheckMessage(raw: string): string | undefined {
  if (!raw.startsWith("publish_check_failed:")) return undefined;
  try {
    const check = JSON.parse(raw.slice("publish_check_failed:".length)) as {
      blockers?: Array<{ userMessage?: string }>;
    };
    return check.blockers?.find((blocker) => blocker.userMessage)?.userMessage
      ?? "题目还有未完成的内容，请补齐后再次发布。";
  } catch {
    return "题目还有未完成的内容，请补齐后再次发布。";
  }
}

function classify(raw: string): { category: UserErrorCategory; userMessage?: string } {
  if (raw.includes("chatgpt_callback_bind_failed")) return { category: "runtime", userMessage: "Codex 登录需要本机 1455 端口。请结束其他正在进行的登录后重试。" };
  if (raw.includes("chatgpt_models_empty")) return { category: "not_ready", userMessage: "当前账号没有可用的 Codex 模型，请检查账号和工作区。" };
  if (raw.includes("usage_limit_reached") || raw.includes("subscription_sharing_usage_limit_exceeded")) return { category: "not_ready", userMessage: "此应用的 ChatGPT 可用额度已达上限。请在设置中管理用量，恢复后重新测试连接。" };
  if (raw.includes("subscription_sharing_user_not_eligible")) return { category: "permission", userMessage: "当前 ChatGPT 账号或工作区暂不支持向此应用提供额度，请检查所选账号。" };
  if (raw.includes("chatgpt_sign_in_required")) return { category: "permission", userMessage: "ChatGPT 授权已失效，请到设置中重新登录。" };
  if (raw.includes("chatgpt_plan_permission_required")) return { category: "permission", userMessage: "尚未授权使用 ChatGPT 额度，请重新登录并允许额度使用。" };
  if (raw.includes("chatgpt_authorization_declined")) return { category: "permission", userMessage: "已取消 ChatGPT 授权，原有模型连接保持可用。" };
  if (raw.includes("chatgpt_login_timeout")) return { category: "not_ready", userMessage: "ChatGPT 登录等待超时，请重新开始登录。" };
  if (raw.includes("chatgpt_secure_storage")) return { category: "runtime", userMessage: "系统凭据库不可用，无法安全保存 ChatGPT 授权，请检查系统凭据服务后重试。" };
  if (raw.includes("chatgpt_id_token") || raw.includes("chatgpt_identity_mismatch") || raw.includes("chatgpt_client_id_mismatch")) return { category: "permission", userMessage: "ChatGPT 身份验证未通过，请重新开始登录。" };
  if (raw.includes("llm_responses_stream_interrupted")) return { category: "runtime", userMessage: "模型连接在返回完整结果前中断，请重试识别。" };
  const publish = publishCheckMessage(raw);
  if (publish) return { category: "validation", userMessage: publish };
  if (raw.includes("EDIT_VERSION_CONFLICT")) {
    return { category: "conflict", userMessage: "这道题在别处也被改过，请刷新后重试。" };
  }
  if (raw.includes("AUTHORING_PATCH_CONTENT_CONFLICT")) {
    return { category: "conflict", userMessage: "这段内容已被更新，请重新选中文字后设置格式。" };
  }
  if (raw.includes("ITEM_DS_NOT_SEEDED") || raw.includes("AUTHORING_V2_NOT_AVAILABLE")) {
    return { category: "not_ready", userMessage: "这道题还没有生成可编辑的题稿。运行本地识别后就能编辑。" };
  }
  if (raw.includes("ITEM_NOT_FOUND")) {
    return { category: "not_found", userMessage: "这道题已不在题库中，请返回题库刷新。" };
  }
  if (raw.includes("LLM_SUGGESTION_STALE")) {
    return { category: "conflict", userMessage: "这条云端建议是在更早的版本上生成的，已不能直接采用。请重新运行云端检查后再确认。" };
  }
  if (raw.includes("LLM_SUGGESTION_AUTHORITATIVE_STORE_IS_V2")) {
    return { category: "not_ready", userMessage: "这道题的权威稿已经是新版格式，云端建议需要通过新版编辑流程应用。" };
  }
  // 一键发布（点击即确认）与题库保存的错误：只剩硬性安全/IO 问题，给出能照做的一句话。
  if (raw.includes("PUBLISH_FORCE_OVERRIDE_INVALID")) {
    return { category: "validation", userMessage: "发布请求无效，请重新点击发布。" };
  }
  if (raw.includes("PUBLISH_DUPLICATE_EXAM_ID")) {
    return { category: "validation", userMessage: "选中的题目里有试卷编号重复，请改掉其中一道的编号后再发布。" };
  }
  if (raw.includes("nas_package_v2_lock_busy")) {
    return { category: "conflict", userMessage: "另一次发布正在进行，请稍后再试。" };
  }
  if (raw.includes("ITEM_SOURCE_PURGED_AFTER_PUBLISH")) {
    return { category: "not_ready", userMessage: "原文件已在发布后删除，不能重新识别；题目仍可编辑、保存和发布。" };
  }
  if (raw.includes("authoring_v2_export_blocked")) {
    // 发布门禁的具体原因直接决定用户下一步动作，不能都压成一句话。
    if (raw.includes("human_verification_required")) {
      return { category: "validation", userMessage: "请先逐题确认内容，确认后才能发布。" };
    }
    if (raw.includes("source_review_stale") || raw.includes("source_review_unresolved")) {
      return { category: "validation", userMessage: "原文件复核还没处理完，请先回到识别结果页确认。" };
    }
    if (raw.includes("quality_state=review_required")) {
      return { category: "validation", userMessage: "这道题还有待确认的内容，处理完界面里列出的问题后可以发布。" };
    }
    if (raw.includes("quality_state=blocked") || raw.includes("hard_failures=")) {
      return { category: "validation", userMessage: "这道题存在必须修复的内容缺陷，请按问题列表逐项处理。" };
    }
    if (raw.includes("unresolved_answers=")) {
      return { category: "validation", userMessage: "还有题目没有答案，补齐后才能发布。" };
    }
    if (raw.includes("ai_fallback=") || raw.includes("partial_failures=")) {
      return { category: "validation", userMessage: "这道题有部分内容没有识别完成，请手动补齐后再发布。" };
    }
    // 旧导出入口（无界面调用方）仍是严格门禁；产品发布按钮不会再收到这个错误。
    return { category: "validation", userMessage: "这道题还有未完成的内容，暂时不能用这个方式导出；请先保存，再到「题库」组卷发布。" };
  }
  // 矩阵追加（新增一个单题作答组）的机器码。
  if (raw.includes("RESPONSE_GROUP_TEMPLATE_REQUIRED")) {
    return { category: "validation", userMessage: "这组题没有可参照的作答组，无法添加，请刷新后重试。" };
  }
  if (raw.includes("RESPONSE_GROUP_ALREADY_EXISTS")) {
    return { category: "conflict", userMessage: "新题的作答组编号已被占用，请刷新后重试。" };
  }
  if (raw.includes("RESPONSE_GROUP_SLOT_MISMATCH")) {
    return { category: "validation", userMessage: "新题的作答位与作答组不一致，这次添加没有生效，请重试。" };
  }
  // 显式重新编号的机器码。
  const collision = raw.match(/RENUMBER_COLLISION:(\d+)/);
  if (collision) {
    return { category: "conflict", userMessage: `与其他题组的第 ${collision[1]} 题冲突，请改用全卷重新编号。` };
  }
  if (raw.includes("RENUMBER_SCOPE_INVALID")) {
    return { category: "validation", userMessage: "重新编号的范围无效，请重试。" };
  }
  if (raw.includes("RENUMBER_START_INVALID")) {
    return { category: "validation", userMessage: "起始题号无效，请输入正整数。" };
  }
  if (raw.includes("RENUMBER_SLOT_REUSED")) {
    return { category: "validation", userMessage: "同一道题出现在多处，无法重新编号，请先检查题目结构。" };
  }
  // 结构编辑（删除 / 添加 / 撤销）的机器码：只留一句能照做的人话。
  if (raw.includes("AUTHORING_PATCH_LAST_ANSWER_SLOT")) {
    return { category: "validation", userMessage: "每组至少保留一题，可删除整组。" };
  }
  if (raw.includes("CLOUD_REVIEW_IN_PROGRESS")) {
    return { category: "conflict", userMessage: "云端校核进行中，暂时不能修改题目结构，请等校核结束后再试。" };
  }
  if (raw.includes("AUTHORING_PATCH_RESTORE_CONFLICT")) {
    return { category: "conflict", userMessage: "内容已被修改，无法撤销这一步。" };
  }
  if (raw.includes("PAPER_ITEM_NOT_CONFIRMED")) {
    return { category: "validation", userMessage: "试卷里有题目尚未确认入库，请先在导入页确认入库。" };
  }
  if (raw.includes("LIBRARY_ITEM_IN_USE")) {
    return { category: "conflict", userMessage: "已发布或正被 NAS 当前试卷使用，不能退回待确认。" };
  }
  if (raw.includes("LIBRARY_ITEM_NOT_CONFIRMABLE")) {
    return { category: "validation", userMessage: "这道题当前还不能确认入库，请等识别完成后再确认。" };
  }
  if (raw.includes("requires_tauri_runtime")) {
    return { category: "runtime", userMessage: "这个操作需要在桌面应用中运行。" };
  }
  if (raw.includes("source_file_too_large")) {
    return { category: "too_large", userMessage: "文件太大，无法导入。" };
  }
  if (raw.startsWith("library_v2_tx")) {
    return { category: "unknown", userMessage: "保存没有完成，请稍后重试。" };
  }
  if (/permission|denied|readonly|read-only/i.test(raw)) {
    return { category: "permission", userMessage: "目标目录不可写，请检查权限。" };
  }
  return { category: "unknown" };
}

/** 把任意错误归一化为「用户文案 + 内部细节」。 */
export function toUserFacingError(error: unknown, fallback: string = DEFAULT_FALLBACK): UserFacingError {
  const raw = rawMessage(error);
  const { category, userMessage } = classify(raw);
  const code = extractCode(raw);
  if (userMessage) return { category, code, userMessage, internalDetail: raw };
  // 已是人话（含中文）的错误直接透传，例如结构操作抛出的中文提示。
  if (CJK_PATTERN.test(raw)) return { category, code, userMessage: raw, internalDetail: raw };
  return { category, code, userMessage: fallback, internalDetail: raw };
}

/** 便捷函数：只取用户文案。 */
export function userMessageOf(error: unknown, fallback?: string): string {
  return toUserFacingError(error, fallback).userMessage;
}
