// 供应商配置处理工具函数

import type { TemplateValueConfig } from "../config/claudeProviderPresets";
import type { CodexApiFormat } from "@/types";
import { deepClone } from "@/utils/deepClone";
import i18n from "@/i18n";
import { normalizeTomlText } from "@/utils/textNormalization";
import { parse as parseToml } from "smol-toml";

const isPlainObject = (value: unknown): value is Record<string, any> => {
  return Object.prototype.toString.call(value) === "[object Object]";
};

/**
 * 遍历配置对象时必须跳过的键。
 *
 * `JSON.parse('{"__proto__":{…}}')` 产生的 `__proto__` 是**自有可枚举属性**，
 * 会被 `Object.entries` 取出；而 `isPlainObject(target["__proto__"])` 对
 * `Object.prototype` 返回 true，于是递归直接写进全局原型。通用配置片段
 * (`settings.common_config_*`) 会被 WebDAV/S3 同步的远端覆盖，所以这条路径
 * 不需要 XSS 就可达。
 *
 * 正常流程里片段在入口已经过 `sanitizeSnippet`，下面三个遍历函数
 * (`deepMerge` / `deepRemove` / `isSubset`) 不会再见到这些键；它们各自仍带一层
 * 检查，是为了让每个函数**单独拿出来用也是安全的**，不依赖调用方记得先净化。
 */
const FORBIDDEN_MERGE_KEYS = new Set(["__proto__", "constructor", "prototype"]);

/**
 * 递归剥掉禁键，得到"实际会被写进配置的那份片段"。
 *
 * 只给**读取侧**（`hasCommonConfigSnippet` / `hasTomlCommonConfigSnippet`）用，
 * 写入侧不需要——`deepMerge` / `deepRemove` 自身就跳过禁键，净化前后输出相同。
 *
 * 之所以读取侧非做不可：两侧对禁键的处理**语义不同**。写入侧是"跳过这个键、
 * 继续处理其余字段"，而 `isSubset` 出于安全必须"见到禁键就整体否决"。于是
 * `{"env":{"A":"1"},"__proto__":{}}` 会真的写入 `env.A`，却被判定成"未应用"——
 * 片段部分生效，而开关永远显示未启用。
 *
 * 让读取侧先净化，比对的就是写入侧真正会产生的那份内容，两边不再各说各话。
 */
const sanitizeSnippet = (value: any): any => {
  if (Array.isArray(value)) return value.map(sanitizeSnippet);
  if (!isPlainObject(value)) return value;

  const cleaned: Record<string, any> = {};
  for (const [key, child] of Object.entries(value)) {
    if (FORBIDDEN_MERGE_KEYS.has(key)) continue;
    cleaned[key] = sanitizeSnippet(child);
  }
  return cleaned;
};

const deepMerge = (
  target: Record<string, any>,
  source: Record<string, any>,
): Record<string, any> => {
  Object.entries(source).forEach(([key, value]) => {
    if (FORBIDDEN_MERGE_KEYS.has(key)) return;

    if (isPlainObject(value)) {
      if (!isPlainObject(target[key])) {
        target[key] = {};
      }
      deepMerge(target[key], value);
    } else {
      // 直接覆盖非对象字段（数组/基础类型）
      target[key] = value;
    }
  });
  return target;
};

const deepRemove = (
  target: Record<string, any>,
  source: Record<string, any>,
) => {
  Object.entries(source).forEach(([key, value]) => {
    // 同 deepMerge：这里更危险——`"__proto__" in target` 恒为 true（`in` 查
    // 原型链），不跳过会递归进 `Object.prototype` 并 `delete` 掉它的属性。
    if (FORBIDDEN_MERGE_KEYS.has(key)) return;
    if (!(key in target)) return;

    if (isPlainObject(value) && isPlainObject(target[key])) {
      // 只移除完全匹配的嵌套属性
      deepRemove(target[key], value);
      if (Object.keys(target[key]).length === 0) {
        delete target[key];
      }
    } else if (isSubset(target[key], value)) {
      // 只有当值完全匹配时才删除
      delete target[key];
    }
  });
};

const isSubset = (target: any, source: any): boolean => {
  if (isPlainObject(source)) {
    if (!isPlainObject(target)) return false;
    return Object.entries(source).every(([key, value]) => {
      // 兜底（正常流程已被 sanitizeSnippet 剥掉）。这里只读不写，不会污染原型，
      // 但不拦就会走进 `target["__proto__"]`（索引查原型链），拿
      // `Object.prototype` 去比对——`{"__proto__":{}}` 会被判成**任何**配置的子集。
      // 选择否决而不是跳过：万一有调用方绕过净化，"误报未应用"（用户再点一次，
      // 合并是幂等的）比"误报已应用"安全。
      if (FORBIDDEN_MERGE_KEYS.has(key)) return false;
      // 继承来的键不算"配置里有这一项"，必须是自有属性。
      if (!Object.prototype.hasOwnProperty.call(target, key)) return false;
      return isSubset(target[key], value);
    });
  }

  if (Array.isArray(source)) {
    if (!Array.isArray(target) || target.length !== source.length) return false;
    return source.every((item, index) => isSubset(target[index], item));
  }

  return target === source;
};

export interface UpdateCommonConfigResult {
  updatedConfig: string;
  error?: string;
}

// 验证JSON配置格式
export const validateJsonConfig = (
  value: string,
  fieldName: string = i18n.t("configValidation.config", {
    defaultValue: "Configuration",
  }),
): string => {
  if (!value.trim()) {
    return "";
  }
  try {
    const parsed = JSON.parse(value);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
      return i18n.t("configValidation.mustBeObject", {
        field: fieldName,
        defaultValue: "{{field}} must be a JSON object",
      });
    }
    return "";
  } catch {
    return i18n.t("configValidation.invalidJson", {
      field: fieldName,
      defaultValue: "{{field}} has invalid JSON syntax",
    });
  }
};

// 将通用配置片段写入/移除 settingsConfig
export const updateCommonConfigSnippet = (
  jsonString: string,
  snippetString: string,
  enabled: boolean,
): UpdateCommonConfigResult => {
  let config: Record<string, any>;
  try {
    config = jsonString ? JSON.parse(jsonString) : {};
  } catch (err) {
    return {
      updatedConfig: jsonString,
      error: i18n.t("configValidation.applyFailed", {
        defaultValue:
          "Configuration JSON could not be parsed; common configuration was not applied",
      }),
    };
  }

  if (!snippetString.trim()) {
    return {
      updatedConfig: JSON.stringify(config, null, 2),
    };
  }

  // 使用统一的验证函数
  const snippetError = validateJsonConfig(
    snippetString,
    i18n.t("configValidation.commonSnippet", {
      defaultValue: "Common configuration snippet",
    }),
  );
  if (snippetError) {
    return {
      updatedConfig: JSON.stringify(config, null, 2),
      error: snippetError,
    };
  }

  // 这里不必净化：deepMerge / deepRemove 自身就跳过禁键，净化前后输出逐字节相同。
  // 需要净化的是**读取侧**（hasCommonConfigSnippet），原因见 sanitizeSnippet。
  const snippet = JSON.parse(snippetString) as Record<string, any>;

  if (enabled) {
    const merged = deepMerge(deepClone(config), snippet);
    return {
      updatedConfig: JSON.stringify(merged, null, 2),
    };
  }

  const cloned = deepClone(config);
  deepRemove(cloned, snippet);
  return {
    updatedConfig: JSON.stringify(cloned, null, 2),
  };
};

// 检查当前配置是否已包含通用配置片段
export const hasCommonConfigSnippet = (
  jsonString: string,
  snippetString: string,
): boolean => {
  try {
    if (!snippetString.trim()) return false;
    const config = jsonString ? JSON.parse(jsonString) : {};
    const parsed = JSON.parse(snippetString);
    if (!isPlainObject(parsed)) return false;
    // 与 updateCommonConfigSnippet 用同一份净化结果比对。
    const snippet = sanitizeSnippet(parsed);
    // 全是禁键时净化后为空对象——空片段什么也没应用，不能报"已启用"
    //（`isSubset(config, {})` 对任何配置都是 true）。
    if (Object.keys(snippet).length === 0) return false;
    return isSubset(config, snippet);
  } catch (err) {
    return false;
  }
};

// 读取配置中的 API Key（支持 Claude, Codex, Gemini）
export const getApiKeyFromConfig = (
  jsonString: string,
  appType?: string,
): string => {
  try {
    const config = JSON.parse(jsonString);

    // 优先检查顶层 apiKey 字段（用于 Bedrock API Key 等预设）
    if (
      typeof config?.apiKey === "string" &&
      config.apiKey &&
      !config.apiKey.includes("${")
    ) {
      return config.apiKey;
    }

    const env = config?.env;

    if (!env) return "";

    // Gemini API Key
    if (appType === "gemini") {
      const geminiKey = env.GEMINI_API_KEY;
      return typeof geminiKey === "string" ? geminiKey : "";
    }

    // Codex API Key
    if (appType === "codex") {
      const codexKey = env.CODEX_API_KEY;
      return typeof codexKey === "string" ? codexKey : "";
    }

    // Claude API Key (优先 ANTHROPIC_AUTH_TOKEN，其次 ANTHROPIC_API_KEY)
    const token = env.ANTHROPIC_AUTH_TOKEN;
    const apiKey = env.ANTHROPIC_API_KEY;
    const value =
      typeof token === "string"
        ? token
        : typeof apiKey === "string"
          ? apiKey
          : "";
    return value;
  } catch (err) {
    return "";
  }
};

// 模板变量替换
export const applyTemplateValues = (
  config: any,
  templateValues: Record<string, TemplateValueConfig> | undefined,
): any => {
  const resolvedValues = Object.fromEntries(
    Object.entries(templateValues ?? {}).map(([key, value]) => {
      const resolvedValue =
        value.editorValue !== undefined
          ? value.editorValue
          : (value.defaultValue ?? "");
      return [key, resolvedValue];
    }),
  );

  const replaceInString = (str: string): string => {
    return Object.entries(resolvedValues).reduce((acc, [key, value]) => {
      const placeholder = `\${${key}}`;
      if (!acc.includes(placeholder)) {
        return acc;
      }
      return acc.split(placeholder).join(value ?? "");
    }, str);
  };

  const traverse = (obj: any): any => {
    if (typeof obj === "string") {
      return replaceInString(obj);
    }
    if (Array.isArray(obj)) {
      return obj.map(traverse);
    }
    if (obj && typeof obj === "object") {
      const result: any = {};
      for (const [key, value] of Object.entries(obj)) {
        result[key] = traverse(value);
      }
      return result;
    }
    return obj;
  };

  return traverse(config);
};

// 判断配置中是否存在 API Key 字段
export const hasApiKeyField = (
  jsonString: string,
  appType?: string,
): boolean => {
  try {
    const config = JSON.parse(jsonString);

    // 检查顶层 apiKey 字段（用于 Bedrock API Key 等预设）
    if (Object.prototype.hasOwnProperty.call(config, "apiKey")) {
      return true;
    }

    const env = config?.env ?? {};

    if (appType === "gemini") {
      return Object.prototype.hasOwnProperty.call(env, "GEMINI_API_KEY");
    }

    if (appType === "codex") {
      return Object.prototype.hasOwnProperty.call(env, "CODEX_API_KEY");
    }

    return (
      Object.prototype.hasOwnProperty.call(env, "ANTHROPIC_AUTH_TOKEN") ||
      Object.prototype.hasOwnProperty.call(env, "ANTHROPIC_API_KEY")
    );
  } catch (err) {
    return false;
  }
};

// 写入/更新配置中的 API Key，默认不新增缺失字段
export const setApiKeyInConfig = (
  jsonString: string,
  apiKey: string,
  options: {
    createIfMissing?: boolean;
    appType?: string;
    apiKeyField?: string;
  } = {},
): string => {
  const { createIfMissing = false, appType, apiKeyField } = options;
  try {
    const config = JSON.parse(jsonString);

    // 优先检查顶层 apiKey 字段（用于 Bedrock API Key 等预设）
    if (Object.prototype.hasOwnProperty.call(config, "apiKey")) {
      config.apiKey = apiKey;
      return JSON.stringify(config, null, 2);
    }

    if (!config.env) {
      if (!createIfMissing) return jsonString;
      config.env = {};
    }
    const env = config.env as Record<string, any>;

    // Gemini API Key
    if (appType === "gemini") {
      if ("GEMINI_API_KEY" in env) {
        env.GEMINI_API_KEY = apiKey;
      } else if (createIfMissing) {
        env.GEMINI_API_KEY = apiKey;
      } else {
        return jsonString;
      }
      return JSON.stringify(config, null, 2);
    }

    // Codex API Key
    if (appType === "codex") {
      if ("CODEX_API_KEY" in env) {
        env.CODEX_API_KEY = apiKey;
      } else if (createIfMissing) {
        env.CODEX_API_KEY = apiKey;
      } else {
        return jsonString;
      }
      return JSON.stringify(config, null, 2);
    }

    // Claude API Key (优先写入已存在的字段；若两者均不存在且允许创建，则使用 apiKeyField 或默认 AUTH_TOKEN 字段)
    if ("ANTHROPIC_AUTH_TOKEN" in env) {
      env.ANTHROPIC_AUTH_TOKEN = apiKey;
    } else if ("ANTHROPIC_API_KEY" in env) {
      env.ANTHROPIC_API_KEY = apiKey;
    } else if (createIfMissing) {
      env[apiKeyField ?? "ANTHROPIC_AUTH_TOKEN"] = apiKey;
    } else {
      return jsonString;
    }
    return JSON.stringify(config, null, 2);
  } catch (err) {
    return jsonString;
  }
};

// ========== TOML Config Utilities ==========

// TOML 片段的合并/剥离必须走后端命令（configApi.updateTomlCommonConfigSnippet，
// toml_edit 保注释保键序）。禁止在前端用 smol-toml parse→merge→stringify
// 整文档重序列化：注释全丢、键序重排、还会生成多余的空父表头。

// Check if TOML config already contains the common config snippet (structural subset check)
export const hasTomlCommonConfigSnippet = (
  tomlString: string,
  snippetString: string,
): boolean => {
  if (!snippetString.trim()) return false;

  try {
    const config = parseToml(normalizeTomlText(tomlString || ""));
    // 与 JSON 侧同样净化：smol-toml 也会把 `["__proto__"]` 这类表头解析成自有键。
    const snippet = sanitizeSnippet(
      parseToml(normalizeTomlText(snippetString)),
    );
    if (!isPlainObject(snippet) || Object.keys(snippet).length === 0) {
      return false;
    }
    return isSubset(config, snippet);
  } catch {
    // Fallback to text-based matching if TOML parsing fails
    const norm = (s: string) => s.replace(/\s+/g, " ").trim();
    return norm(tomlString).includes(norm(snippetString));
  }
};

// ========== Codex base_url utils ==========

const TOML_BASE_URL_PATTERN =
  /^\s*base_url\s*=\s*(?:"((?:\\.|[^"\\\r\n])*)"|'([^'\r\n]*)')\s*(?:#.*)?$/;
const TOML_OPENAI_BASE_URL_PATTERN =
  /^\s*openai_base_url\s*=\s*(?:"((?:\\.|[^"\\\r\n])*)"|'([^'\r\n]*)')\s*(?:#.*)?$/;
const TOML_EXPERIMENTAL_BEARER_TOKEN_PATTERN =
  /^\s*experimental_bearer_token\s*=\s*(["'])([^"'\r\n]+)\1\s*(?:#.*)?$/;
const TOML_EXPERIMENTAL_BEARER_TOKEN_REPLACE_PATTERN =
  /^(\s*experimental_bearer_token\s*=\s*)(?:"(?:\\.|[^"\\\r\n])*"|'[^'\r\n]*')(\s*(?:#.*)?)$/;
// 双引号基本字符串（支持 \" \\ 等转义序列，识别 setCodexModelName 自己的
// 转义输出），提取后需反转义。刻意只做整行严格匹配、不做键名宽匹配——
// 宽匹配会误伤多行字符串里长得像赋值的文本；认不出的怪值由用户负责。
const TOML_MODEL_DOUBLE_QUOTED_PATTERN =
  /^\s*model\s*=\s*"((?:[^"\\\r\n]|\\.)*)"\s*(?:#.*)?$/;
// 单引号字面字符串（TOML 语义：无转义）
const TOML_MODEL_SINGLE_QUOTED_PATTERN =
  /^\s*model\s*=\s*'([^'\r\n]*)'\s*(?:#.*)?$/;
const TOML_WIRE_API_PATTERN =
  /^\s*wire_api\s*=\s*(["'])([^"'\r\n]+)\1\s*(?:#.*)?$/;
const TOML_MODEL_PROVIDER_LINE_PATTERN =
  /^\s*model_provider\s*=\s*(["'])([^"'\r\n]+)\1\s*(?:#.*)?$/;
const TOML_PROVIDER_NAME_PATTERN =
  /^\s*name\s*=\s*(["'])([^"'\r\n]+)\1\s*(?:#.*)?$/;
const TOML_PROVIDER_NAME_REPLACE_PATTERN =
  /^(\s*name\s*=\s*)(?:"(?:\\.|[^"\\\r\n])*"|'[^'\r\n]*')(\s*(?:#.*)?)$/;
const CODEX_RESERVED_MODEL_PROVIDER_IDS = new Set([
  "amazon-bedrock",
  "openai",
  "ollama",
  "lmstudio",
  "oss",
  "ollama-chat",
]);
const CODEX_OPENAI_MODEL_PROVIDER_ID = "openai";
const CODEX_GCP_MODEL_PROVIDER_ID = "gcp";

interface TomlSectionRange {
  bodyEndIndex: number;
  bodyStartIndex: number;
  headerLineIndex: number;
}

interface TomlAssignmentMatch {
  arrayTable?: boolean;
  index: number;
  sectionName?: string;
  value: string;
}

const finalizeTomlText = (lines: string[]): string => {
  const stringLines = getTomlMultilineStringLines(lines);
  const normalized: string[] = [];
  for (let index = 0; index < lines.length; index += 1) {
    const line = lines[index];
    // Normalize section spacing without changing the value of multiline text.
    if (
      !stringLines[index] &&
      line === "" &&
      (normalized.length === 0 || normalized[normalized.length - 1] === "")
    ) {
      continue;
    }
    normalized.push(line);
  }
  const lastIndex = lines.length - 1;
  if (
    normalized.length > 0 &&
    !stringLines[lastIndex] &&
    lines[lastIndex] === "" &&
    lines[lastIndex - 1] === ""
  ) {
    normalized.push("");
  }
  return normalized.join("\n");
};

const tomlTableName = (...segments: string[]): string =>
  segments
    .map((segment) =>
      /^[A-Za-z0-9_-]+$/.test(segment) ? segment : tomlBasicString(segment),
    )
    .join(".");

const getTomlTablePath = (
  value: unknown,
  path: string[] = [],
): string[] | undefined => {
  if (!value || typeof value !== "object" || Array.isArray(value)) {
    return undefined;
  }
  const entries = Object.entries(value);
  if (entries.length === 0) return path;
  if (entries.length !== 1) return undefined;
  return getTomlTablePath(entries[0][1], [...path, entries[0][0]]);
};

const normalizeTomlTableName = (header: string): string => {
  try {
    const tablePath = getTomlTablePath(parseToml(`[${header}]`));
    return tablePath?.length ? tomlTableName(...tablePath) : header;
  } catch {
    return header;
  }
};

interface TomlTableHeader {
  arrayTable: boolean;
  name?: string;
}

const hasArrayValue = (value: unknown): boolean => {
  if (Array.isArray(value)) return true;
  if (!value || typeof value !== "object") return false;
  return Object.values(value).some(hasArrayValue);
};

const getTomlTableHeader = (line: string): TomlTableHeader | undefined => {
  const candidate = line.trimStart();
  if (!candidate.startsWith("[")) return undefined;

  try {
    const parsed = parseToml(candidate);
    const tablePath = getTomlTablePath(parsed);
    if (tablePath?.length) {
      return { arrayTable: false, name: tomlTableName(...tablePath) };
    }
    if (hasArrayValue(parsed)) return { arrayTable: true };
  } catch {
    // Invalid or non-header TOML lines are ignored by the source-preserving scan.
  }
  return undefined;
};

const getTomlMultilineStringLines = (lines: string[]): boolean[] => {
  let delimiter: '"""' | "'''" | undefined;
  return lines.map((line) => {
    const insideString = delimiter !== undefined;
    let index = 0;
    while (index < line.length) {
      if (delimiter) {
        if (delimiter === '"""' && line[index] === "\\") {
          index += 2;
          continue;
        }
        if (line.startsWith(delimiter, index)) {
          const quote = delimiter[0];
          let end = index + 3;
          while (end < index + 5 && line[end] === quote) end += 1;
          delimiter = undefined;
          index = end;
          continue;
        }
        index += 1;
        continue;
      }

      const ch = line[index];
      if (ch === "#") break;
      if (line.startsWith('"""', index) || line.startsWith("'''", index)) {
        delimiter = line.startsWith('"""', index) ? '"""' : "'''";
        index += 3;
        continue;
      }
      if (ch === '"') {
        index += 1;
        while (index < line.length && line[index] !== '"') {
          index += line[index] === "\\" ? 2 : 1;
        }
        index += 1;
        continue;
      }
      if (ch === "'") {
        const end = line.indexOf("'", index + 1);
        index = end === -1 ? line.length : end + 1;
        continue;
      }
      index += 1;
    }
    return insideString;
  });
};

const getTomlSectionRange = (
  lines: string[],
  sectionName: string,
): TomlSectionRange | undefined => {
  const targetName = normalizeTomlTableName(sectionName);
  const stringLines = getTomlMultilineStringLines(lines);
  let headerLineIndex = -1;

  for (let index = 0; index < lines.length; index += 1) {
    if (stringLines[index]) continue;
    const header = getTomlTableHeader(lines[index]);
    if (!header) continue;

    if (headerLineIndex !== -1) {
      return {
        bodyStartIndex: headerLineIndex + 1,
        bodyEndIndex: index,
        headerLineIndex,
      };
    }
    if (header.arrayTable || !header.name) continue;

    if (header.name === targetName) headerLineIndex = index;
  }

  if (headerLineIndex === -1) {
    return undefined;
  }

  return {
    bodyStartIndex: headerLineIndex + 1,
    bodyEndIndex: lines.length,
    headerLineIndex,
  };
};

const getTopLevelEndIndex = (lines: string[]): number => {
  const stringLines = getTomlMultilineStringLines(lines);
  const firstSectionIndex = lines.findIndex(
    (line, index) =>
      !stringLines[index] && getTomlTableHeader(line) !== undefined,
  );
  return firstSectionIndex === -1 ? lines.length : firstSectionIndex;
};

const getTomlSectionInsertIndex = (
  lines: string[],
  sectionRange: TomlSectionRange,
): number => {
  let insertIndex = sectionRange.bodyEndIndex;
  while (
    insertIndex > sectionRange.bodyStartIndex &&
    lines[insertIndex - 1].trim() === ""
  ) {
    insertIndex -= 1;
  }
  return insertIndex;
};

const getCodexModelProviderName = (configText: string): string | undefined => {
  const normalized = normalizeTomlText(configText);
  try {
    const parsed = parseToml(normalized) as Record<string, any>;
    const providerName =
      typeof parsed.model_provider === "string"
        ? parsed.model_provider.trim()
        : undefined;
    if (providerName) return providerName;
  } catch {
    // Fall back to a top-level line scan while the user is editing invalid TOML.
  }

  const lines = normalized.split("\n");
  const index = getTopLevelModelProviderLineIndex(lines);
  if (index === -1) return undefined;
  const match = lines[index].match(TOML_MODEL_PROVIDER_LINE_PATTERN);
  const providerName = match?.[2]?.trim();
  return providerName || undefined;
};

const getCodexProviderSectionName = (
  configText: string,
): string | undefined => {
  const providerName = getCodexModelProviderName(configText);
  return providerName
    ? tomlTableName("model_providers", providerName)
    : undefined;
};

const isCodexBuiltinOpenAiProviderName = (
  providerName: string | undefined,
): boolean =>
  providerName?.trim().toLowerCase() === CODEX_OPENAI_MODEL_PROVIDER_ID;

const isCustomCodexModelProviderId = (providerName: string): boolean => {
  const id = providerName.trim();
  return (
    Boolean(id) &&
    id !== CODEX_GCP_MODEL_PROVIDER_ID &&
    !CODEX_RESERVED_MODEL_PROVIDER_IDS.has(id.toLowerCase())
  );
};

const getCodexCustomProviderSectionName = (
  configText: string,
): string | undefined => {
  const providerName = getCodexModelProviderName(configText);
  return providerName && isCustomCodexModelProviderId(providerName)
    ? tomlTableName("model_providers", providerName)
    : undefined;
};

const findTomlAssignmentInRange = (
  lines: string[],
  pattern: RegExp,
  startIndex: number,
  endIndex: number,
  sectionName?: string,
): TomlAssignmentMatch | undefined => {
  const stringLines = getTomlMultilineStringLines(lines);
  for (let index = startIndex; index < endIndex; index += 1) {
    if (stringLines[index]) continue;
    const match = lines[index].match(pattern);
    const value = match?.[2] ?? match?.[1];
    if (value) {
      return {
        index,
        sectionName,
        value,
      };
    }
  }

  return undefined;
};

const findTomlAssignmentsInRange = (
  lines: string[],
  pattern: RegExp,
  startIndex: number,
  endIndex: number,
  sectionName?: string,
): TomlAssignmentMatch[] => {
  const matches: TomlAssignmentMatch[] = [];
  const stringLines = getTomlMultilineStringLines(lines);

  for (let index = startIndex; index < endIndex; index += 1) {
    if (stringLines[index]) continue;
    const match = lines[index].match(pattern);
    const value = match?.[2] ?? match?.[1];
    if (value) {
      matches.push({ index, sectionName, value });
    }
  }

  return matches;
};

const findTomlLineInRange = (
  lines: string[],
  pattern: RegExp,
  startIndex: number,
  endIndex: number,
): number => {
  const stringLines = getTomlMultilineStringLines(lines);
  for (let index = startIndex; index < endIndex; index += 1) {
    if (!stringLines[index] && pattern.test(lines[index])) {
      return index;
    }
  }

  return -1;
};

const findTomlAssignments = (
  lines: string[],
  pattern: RegExp,
): TomlAssignmentMatch[] => {
  const assignments: TomlAssignmentMatch[] = [];
  let currentSectionName: string | undefined;
  let currentArrayTable = false;
  const stringLines = getTomlMultilineStringLines(lines);

  lines.forEach((line, index) => {
    if (stringLines[index]) return;
    const sectionHeader = getTomlTableHeader(line);
    if (sectionHeader) {
      currentArrayTable = sectionHeader.arrayTable;
      currentSectionName = sectionHeader.arrayTable
        ? undefined
        : sectionHeader.name;
      return;
    }

    const match = line.match(pattern);
    const value = match?.[2] ?? match?.[1];
    if (!value) {
      return;
    }

    assignments.push({
      arrayTable: currentArrayTable,
      index,
      sectionName: currentSectionName,
      value,
    });
  });

  return assignments;
};

const isMcpServerSection = (sectionName?: string): boolean =>
  sectionName === "mcp_servers" ||
  sectionName?.startsWith("mcp_servers.") === true;

const isOtherProviderSection = (
  sectionName: string | undefined,
  targetSectionName: string | undefined,
): boolean =>
  Boolean(
    sectionName &&
    sectionName !== targetSectionName &&
    (sectionName === "model_providers" ||
      sectionName.startsWith("model_providers.")),
  );

const getRecoverableBaseUrlAssignments = (
  assignments: TomlAssignmentMatch[],
  targetSectionName: string | undefined,
): TomlAssignmentMatch[] =>
  assignments.filter(
    ({ arrayTable, sectionName }) =>
      !arrayTable &&
      sectionName !== targetSectionName &&
      !isMcpServerSection(sectionName) &&
      !isOtherProviderSection(sectionName, targetSectionName),
  );

const getRecoverableCodexProviderAssignments = getRecoverableBaseUrlAssignments;

const getTopLevelModelProviderLineIndex = (lines: string[]): number => {
  return findTomlLineInRange(
    lines,
    TOML_MODEL_PROVIDER_LINE_PATTERN,
    0,
    getTopLevelEndIndex(lines),
  );
};

const TOML_BASIC_STRING_ESCAPES: Record<string, string> = {
  '"': '\\"',
  "\\": "\\\\",
  "\b": "\\b",
  "\t": "\\t",
  "\n": "\\n",
  "\f": "\\f",
  "\r": "\\r",
};

const escapeTomlBasicString = (value: string): string =>
  value.replace(/["\\\u0000-\u001f]/g, (ch) => {
    const escaped = TOML_BASIC_STRING_ESCAPES[ch];
    if (escaped) return escaped;
    return `\\u${ch.charCodeAt(0).toString(16).padStart(4, "0")}`;
  });

const tomlBasicString = (value: string): string =>
  `"${escapeTomlBasicString(value)}"`;

const TOML_BASIC_STRING_UNESCAPES: Record<string, string> = {
  '"': '"',
  "\\": "\\",
  b: "\b",
  t: "\t",
  n: "\n",
  f: "\f",
  r: "\r",
};

// escapeTomlBasicString 的逆运算；未知转义序列原样保留
const unescapeTomlBasicString = (value: string): string =>
  value.replace(
    /\\(?:u([0-9a-fA-F]{4})|U([0-9a-fA-F]{8})|(.))/g,
    (match, u4, u8, ch) => {
      if (u4 || u8) return String.fromCodePoint(parseInt(u4 || u8, 16));
      return TOML_BASIC_STRING_UNESCAPES[ch] ?? match;
    },
  );

const CODEX_CHAT_WIRE_API_VALUES = new Set([
  "chat",
  "chat_completions",
  "chat-completions",
  "openai_chat",
  "openai-chat",
  "openai_chat_completions",
]);

// 判断给定的 wire_api 字符串是否表示 Codex 的 Chat Completions 协议
export const isCodexChatWireApi = (
  wireApi: string | undefined | null,
): boolean =>
  CODEX_CHAT_WIRE_API_VALUES.has((wireApi ?? "").trim().toLowerCase());

export const isCodexAnthropicWireApi = (
  wireApi: string | undefined | null,
): boolean =>
  [
    "anthropic",
    "anthropic_messages",
    "anthropic-messages",
    "messages",
    "claude",
  ].includes((wireApi ?? "").trim().toLowerCase());

export const codexApiFormatFromWireApi = (
  wireApi: string | undefined | null,
): CodexApiFormat | undefined => {
  if (isCodexChatWireApi(wireApi)) return "openai_chat";
  switch ((wireApi ?? "").trim().toLowerCase()) {
    case "openai_messages":
    case "openai-messages":
      return "openai_messages";
    case "anthropic":
    case "anthropic_messages":
    case "anthropic-messages":
    case "messages":
    case "claude":
      return "anthropic";
    case "responses":
    case "openai_responses":
    case "openai-responses":
      return "openai_responses";
    default:
      return undefined;
  }
};

// 从 Codex 的 TOML 配置文本中提取 wire_api（支持单/双引号）
export const extractCodexWireApi = (
  configText: string | undefined | null,
): string | undefined => {
  try {
    const raw = typeof configText === "string" ? configText : "";
    const text = normalizeTomlText(raw);
    if (!text) return undefined;

    const lines = text.split("\n");
    const providerName = getCodexModelProviderName(text);
    const doc = readCodexProviderToml(raw) ?? readCodexProviderToml(text);
    const providerValue = getCodexProviderTomlField(
      doc,
      providerName,
      "wire_api",
    );
    if (providerValue) return providerValue;
    const targetSectionName = getCodexProviderSectionName(text);

    if (targetSectionName) {
      const sectionRange = getTomlSectionRange(lines, targetSectionName);
      if (sectionRange) {
        const match = findTomlAssignmentInRange(
          lines,
          TOML_WIRE_API_PATTERN,
          sectionRange.bodyStartIndex,
          sectionRange.bodyEndIndex,
          targetSectionName,
        );
        if (match?.value) {
          return match.value;
        }
      }
    }

    const topLevelMatch = findTomlAssignmentInRange(
      lines,
      TOML_WIRE_API_PATTERN,
      0,
      getTopLevelEndIndex(lines),
    );
    if (topLevelMatch?.value) {
      return topLevelMatch.value;
    }

    const fallbackAssignments = getRecoverableCodexProviderAssignments(
      findTomlAssignments(lines, TOML_WIRE_API_PATTERN),
      targetSectionName,
    );
    return fallbackAssignments.length === 1
      ? fallbackAssignments[0].value
      : undefined;
  } catch {
    return undefined;
  }
};

// 在 Codex 的 TOML 配置文本中写入或更新 wire_api 字段
export const setCodexWireApi = (
  configText: string,
  wireApi: "responses" | "chat",
): string => {
  const normalizedText = normalizeTomlText(configText);
  const providerName = getCodexModelProviderName(normalizedText);
  if (providerName === CODEX_GCP_MODEL_PROVIDER_ID) {
    return configText;
  }
  if (providerName) {
    const edit = editInlineOrDottedCodexProviderField(
      configText,
      providerName,
      "wire_api",
      wireApi,
    );
    if (edit !== undefined) return edit;
  }
  const lines = normalizedText ? normalizedText.split("\n") : [];
  const targetSectionName = getCodexProviderSectionName(normalizedText);
  const replacementLine = `wire_api = "${wireApi}"`;
  const allAssignments = findTomlAssignments(lines, TOML_WIRE_API_PATTERN);
  const recoverableAssignments = getRecoverableCodexProviderAssignments(
    allAssignments,
    targetSectionName,
  );

  if (targetSectionName) {
    let targetSectionRange = getTomlSectionRange(lines, targetSectionName);
    const targetMatch = targetSectionRange
      ? findTomlAssignmentInRange(
          lines,
          TOML_WIRE_API_PATTERN,
          targetSectionRange.bodyStartIndex,
          targetSectionRange.bodyEndIndex,
          targetSectionName,
        )
      : undefined;

    if (targetMatch) {
      lines[targetMatch.index] = replacementLine;
      return finalizeTomlText(lines);
    }

    if (recoverableAssignments.length === 1) {
      lines.splice(recoverableAssignments[0].index, 1);
      targetSectionRange = getTomlSectionRange(lines, targetSectionName);
    }

    if (targetSectionRange) {
      const insertIndex = getTomlSectionInsertIndex(lines, targetSectionRange);
      lines.splice(insertIndex, 0, replacementLine);
      return finalizeTomlText(lines);
    }

    if (lines.length > 0 && lines[lines.length - 1].trim() !== "") {
      lines.push("");
    }
    lines.push(`[${targetSectionName}]`, replacementLine);
    return finalizeTomlText(lines);
  }

  const topLevelEndIndex = getTopLevelEndIndex(lines);
  const topLevelMatch = findTomlAssignmentInRange(
    lines,
    TOML_WIRE_API_PATTERN,
    0,
    topLevelEndIndex,
  );
  if (topLevelMatch) {
    lines[topLevelMatch.index] = replacementLine;
    return finalizeTomlText(lines);
  }

  const modelProviderIndex = getTopLevelModelProviderLineIndex(lines);
  if (modelProviderIndex !== -1) {
    lines.splice(modelProviderIndex + 1, 0, replacementLine);
    return finalizeTomlText(lines);
  }

  if (lines.length === 0) {
    return `${replacementLine}\n`;
  }

  lines.splice(topLevelEndIndex, 0, replacementLine);
  return finalizeTomlText(lines);
};

const parseCodexGoalModeOverride = (
  configText: string,
): { text: string; override: boolean | null } | undefined => {
  for (const text of new Set([configText, normalizeTomlText(configText)])) {
    try {
      const { features } = parseToml(text);
      if (features === undefined) return { text, override: null };
      if (Object.prototype.toString.call(features) !== "[object Object]") {
        return undefined;
      }
      const { goals } = features as Record<string, unknown>;
      if (goals === undefined) return { text, override: null };
      if (typeof goals === "boolean") return { text, override: goals };
      return undefined;
    } catch {
      // Leave drafts that cannot be parsed unchanged.
    }
  }
  return undefined;
};

/** Reads the shared override: null is absent; undefined is not editable. */
export const readCodexGoalModeOverride = (
  configText: string,
): boolean | null | undefined =>
  parseCodexGoalModeOverride(configText)?.override;

// Split only at statement newlines or outer inline-table commas. Strings,
// comments, and nested values may contain either without starting a new key.
function* goalModeTomlEntries(text: string, start = 0, inline = false) {
  const tokens =
    /"""(?:\\[\s\S]|"(?!"")|[^"\\])*"{3,5}|'''(?:'(?!'')|[^'])*'{3,5}|"(?:\\.|[^"\\\r\n])*"|'[^'\r\n]*'|#[^\r\n]*|[\n,\[\]{}]/g;
  tokens.lastIndex = start;
  let depth = 0;
  let token: RegExpExecArray | null;
  while ((token = tokens.exec(text))) {
    const value = token[0];
    const end = token.index;
    if (depth === 0 && inline && value === "}") {
      yield { start, end };
      return;
    }
    if (depth === 0 && value === (inline ? "," : "\n")) {
      yield { start, end };
      start = end + 1;
    } else if (value === "{" || value === "[") {
      depth += 1;
    } else if (value === "}" || value === "]") {
      depth -= 1;
    }
  }
  yield { start, end: text.length };
}

const goalModeTomlKey = String.raw`(?:[A-Za-z0-9_-]+|"(?:\\.|[^"\\\r\n])*"|'[^'\r\n]*')`;
const goalModeTomlAssignment = new RegExp(
  String.raw`^(?<leading>(?:[\t \r\n]|#[^\r\n]*\r?\n)*)(?<key>${goalModeTomlKey}(?:[\t ]*\.[\t ]*${goalModeTomlKey})*)[\t ]*=[\t ]*`,
);

const editInlineGoalMode = (
  text: string,
  start: number,
  enabled: boolean | null,
): string => {
  let separator = -1;
  let firstKeyStart: number | undefined;
  for (const entry of goalModeTomlEntries(text, start, true)) {
    const member = text.slice(entry.start, entry.end);
    const assignment = member.match(goalModeTomlAssignment);
    if (assignment?.groups) {
      const keyStart = entry.start + assignment.groups.leading.length;
      firstKeyStart ??= keyStart;
      if (normalizeTomlTableName(assignment.groups.key) === "goals") {
        const valueStart = entry.start + assignment[0].length;
        const value = text
          .slice(valueStart, entry.end)
          .match(/^(true|false)\b/);
        if (!value) return text;
        const valueEnd = valueStart + value[0].length;
        if (enabled !== null) {
          return (
            text.slice(0, valueStart) + String(enabled) + text.slice(valueEnd)
          );
        }

        // Remove one comma as well as the assignment, but retain any comments.
        if (text[entry.end] === ",") {
          return (
            text.slice(0, keyStart) +
            text.slice(valueEnd, entry.end) +
            text.slice(entry.end + 1)
          );
        }
        return (
          (separator < 0
            ? text.slice(0, keyStart)
            : text.slice(0, separator) + text.slice(separator + 1, keyStart)) +
          text.slice(valueEnd)
        );
      }
    }
    if (text[entry.end] === "}" && enabled !== null) {
      const insert = firstKeyStart ?? start;
      const suffix = firstKeyStart !== undefined ? ", " : "";
      return (
        text.slice(0, insert) +
        `goals = ${enabled}${suffix}` +
        text.slice(insert)
      );
    }
    separator = entry.end;
  }
  return text;
};

export const setCodexGoalModeOverride = (
  configText: string,
  enabled: boolean | null,
): string => {
  const parsed = parseCodexGoalModeOverride(configText);
  if (!parsed || parsed.override === enabled) return configText;
  const { text } = parsed;

  const textStart = text.charCodeAt(0) === 0xfeff ? 1 : 0;
  let firstHeader = text.length;
  let featuresHeader: { start: number; end: number } | undefined;
  let featuresEnd = text.length;
  let assignment:
    | {
        start: number;
        end: number;
        keyStart: number;
        valueStart: number;
        valueEnd: number;
      }
    | undefined;
  let dottedFeatures = false;
  let inFeatures = false;
  for (const entry of goalModeTomlEntries(text, textStart)) {
    const statement = text.slice(entry.start, entry.end);
    const header = getTomlTableHeader(statement);
    if (header) {
      if (inFeatures) featuresEnd = entry.start;
      if (firstHeader === text.length) firstHeader = entry.start;
      inFeatures = header.name === "features";
      if (inFeatures) featuresHeader = entry;
      continue;
    }
    if (!inFeatures && firstHeader !== text.length) continue;
    const match = statement.match(goalModeTomlAssignment);
    if (!match?.groups) continue;
    const key = normalizeTomlTableName(match.groups.key);
    const valueStart = entry.start + match[0].length;
    if (!inFeatures && key === "features" && text[valueStart] === "{") {
      return editInlineGoalMode(text, valueStart + 1, enabled);
    }
    if (!inFeatures && key.startsWith("features.")) dottedFeatures = true;
    if (key !== (inFeatures ? "goals" : "features.goals")) continue;
    const value = text.slice(valueStart, entry.end).match(/^(true|false)\b/);
    if (value) {
      assignment = {
        ...entry,
        keyStart: entry.start + match.groups.leading.length,
        valueStart,
        valueEnd: valueStart + value[0].length,
      };
    }
  }

  if (assignment) {
    const { start, end, keyStart, valueStart, valueEnd } = assignment;
    if (enabled !== null) {
      return text.slice(0, valueStart) + String(enabled) + text.slice(valueEnd);
    }
    const comment = text.slice(valueEnd, end).trimStart();
    if (comment.startsWith("#")) {
      return text.slice(0, keyStart) + comment + text.slice(end);
    }
    const after = text[end] === "\n" ? end + 1 : end;
    if (
      featuresHeader &&
      !text.slice(featuresHeader.start, featuresHeader.end).includes("#") &&
      !text.slice(featuresHeader.end, start).trim() &&
      !text.slice(after, featuresEnd).trim()
    ) {
      return text.slice(0, featuresHeader.start) + text.slice(featuresEnd);
    }
    return text.slice(0, start) + text.slice(after);
  }

  if (enabled === null) return configText;
  const newline = text.includes("\r\n") ? "\r\n" : "\n";
  const boundary = featuresHeader ? featuresEnd : firstHeader;
  // Insert before trailing blank lines without changing unrelated formatting.
  const before = text.slice(textStart, boundary);
  const contentEnd = before.trimEnd().length;
  const lineEnd = before.indexOf("\n", contentEnd);
  const insert =
    textStart +
    (contentEnd === 0 ? 0 : lineEnd < 0 ? before.length : lineEnd + 1);
  const leading =
    insert > textStart && text[insert - 1] !== "\n" ? newline : "";
  const trailing = insert < text.length || text.endsWith("\n") ? newline : "";
  if (featuresHeader || dottedFeatures) {
    const key = featuresHeader ? "goals" : "features.goals";
    return (
      text.slice(0, insert) +
      `${leading}${key} = ${enabled}${trailing}` +
      text.slice(insert)
    );
  }
  const gap = insert > textStart ? newline : "";
  const sectionBreak =
    insert === firstHeader && firstHeader < text.length ? newline : "";
  return (
    text.slice(0, insert) +
    `${leading}${gap}[features]${newline}goals = ${enabled}${trailing}${sectionBreak}` +
    text.slice(insert)
  );
};

export const isCodexRemoteCompactionEnabled = (
  configText: string | undefined | null,
): boolean => {
  try {
    const raw = typeof configText === "string" ? configText : "";
    const text = normalizeTomlText(raw);
    if (!text) return false;

    try {
      const parsed = parseToml(text) as Record<string, any>;
      const providerId =
        typeof parsed.model_provider === "string"
          ? parsed.model_provider.trim()
          : "";
      if (!providerId || !isCustomCodexModelProviderId(providerId)) {
        return false;
      }

      return parsed.model_providers?.[providerId]?.name === "OpenAI";
    } catch {
      // Fall back to line scanning while the user is editing invalid TOML.
    }

    const lines = text.split("\n");
    const targetSectionName = getCodexCustomProviderSectionName(text);
    if (!targetSectionName) return false;

    const sectionRange = getTomlSectionRange(lines, targetSectionName);
    if (!sectionRange) return false;

    const nameAssignment = findTomlAssignmentInRange(
      lines,
      TOML_PROVIDER_NAME_PATTERN,
      sectionRange.bodyStartIndex,
      sectionRange.bodyEndIndex,
      targetSectionName,
    );

    return nameAssignment?.value === "OpenAI";
  } catch {
    return false;
  }
};

export const setCodexRemoteCompaction = (
  configText: string,
  enabled: boolean,
  fallbackProviderName?: string,
): string => {
  const normalizedText = normalizeTomlText(configText);
  const lines = normalizedText ? normalizedText.split("\n") : [];
  const targetSectionName = getCodexCustomProviderSectionName(normalizedText);

  if (!targetSectionName) {
    return normalizedText;
  }

  let targetSectionRange = getTomlSectionRange(lines, targetSectionName);
  const replacementName = enabled
    ? "OpenAI"
    : fallbackProviderName?.trim() ||
      getCodexModelProviderName(normalizedText) ||
      "custom";
  const replacementLine = `name = ${tomlBasicString(replacementName)}`;

  if (targetSectionRange) {
    const nameLine = findTomlLineInRange(
      lines,
      TOML_PROVIDER_NAME_REPLACE_PATTERN,
      targetSectionRange.bodyStartIndex,
      targetSectionRange.bodyEndIndex,
    );

    if (nameLine !== -1) {
      lines[nameLine] = lines[nameLine].replace(
        TOML_PROVIDER_NAME_REPLACE_PATTERN,
        `$1${tomlBasicString(replacementName)}$2`,
      );
      return finalizeTomlText(lines);
    }

    lines.splice(
      getTomlSectionInsertIndex(lines, targetSectionRange),
      0,
      replacementLine,
    );
    return finalizeTomlText(lines);
  }

  if (!enabled) return normalizedText;

  if (lines.length > 0 && lines[lines.length - 1].trim() !== "") {
    lines.push("");
  }

  lines.push(`[${targetSectionName}]`, replacementLine);
  targetSectionRange = getTomlSectionRange(lines, targetSectionName);
  return targetSectionRange ? finalizeTomlText(lines) : normalizedText;
};

const readCodexProviderToml = (text: string) => {
  try {
    return parseToml(text);
  } catch {
    return undefined;
  }
};

// Keep TOML dates and arrays out of table lookups, and only read own data
// properties, even if the selected provider ID is also a built-in JS key.
const getOwnCodexTomlValue = (table: unknown, key: string): unknown =>
  isPlainObject(table)
    ? Object.getOwnPropertyDescriptor(table, key)?.value
    : undefined;

const getCodexProviderTomlField = (
  doc: ReturnType<typeof readCodexProviderToml>,
  provider: string | undefined,
  field: "base_url" | "wire_api",
): string | undefined => {
  if (!provider) return undefined;
  const providers = getOwnCodexTomlValue(doc, "model_providers");
  const entry = getOwnCodexTomlValue(providers, provider);
  const value = getOwnCodexTomlValue(entry, field);
  return typeof value === "string" ? value.trim() || undefined : undefined;
};

// The regular line editor remains the fallback for bracket tables and invalid
// drafts. Use source spans for explicit inline/dotted ownership: appending a
// [model_providers.<id>] section can redefine a valid TOML table on form save.
const editInlineOrDottedCodexProviderField = (
  text: string,
  provider: string,
  field: "base_url" | "wire_api",
  value: string,
): string | undefined => {
  const start = text.charCodeAt(0) === 0xfeff ? 1 : 0;
  if (!readCodexProviderToml(text.slice(start))) return undefined;

  const providerPath = tomlTableName("model_providers", provider);
  const target = `${providerPath}.${field}`;
  const replacement = tomlBasicString(value);
  const newline = text.includes("\r\n") ? "\r\n" : "\n";
  const stringValue =
    /^(?:"""(?:\\[\s\S]|"(?!"")|[^"\\])*"{3,5}|'''(?:'(?!'')|[^'])*'{3,5}|"(?:\\.|[^"\\\r\n])*"|'[^'\r\n]*')/;

  const scan = (offset: number, scope?: string): string | undefined => {
    const inline = scope !== undefined;
    let table = scope ?? "";
    let firstKey: number | undefined;
    let previousComma: number | undefined;
    let dotted: { at: number; key: string } | undefined;
    for (const entry of goalModeTomlEntries(text, offset, inline)) {
      const statement = text.slice(entry.start, entry.end);
      const header = !inline && getTomlTableHeader(statement);
      if (header) {
        table = header.name ?? "\0"; // Ignore array-table contents.
        continue;
      }
      const assignment = statement.match(goalModeTomlAssignment);
      if (assignment?.groups) {
        const key = normalizeTomlTableName(assignment.groups.key);
        const path = table ? `${table}.${key}` : key;
        const keyStart = entry.start + assignment.groups.leading.length;
        const valueStart = entry.start + assignment[0].length;
        firstKey ??= keyStart;

        if (
          path === target &&
          (inline || table !== providerPath || assignment.groups.key !== field)
        ) {
          const original = text.slice(valueStart, entry.end).match(stringValue);
          if (!original) return text;
          const valueEnd = valueStart + original[0].length;
          if (value)
            return (
              text.slice(0, valueStart) + replacement + text.slice(valueEnd)
            );
          if (!inline) {
            const comment = text.slice(valueEnd, entry.end).trim();
            if (comment.startsWith("#"))
              return (
                text.slice(0, keyStart) +
                comment +
                text.slice(entry.end - (text[entry.end - 1] === "\r" ? 1 : 0))
              );
            return (
              text.slice(0, keyStart) +
              text.slice(entry.end + (text[entry.end] === "\n" ? 1 : 0))
            );
          }
          if (text[entry.end] === ",")
            return (
              text.slice(0, keyStart) +
              text.slice(valueEnd, entry.end) +
              text.slice(entry.end + 1)
            );
          return (
            (previousComma === undefined
              ? text.slice(0, keyStart)
              : text.slice(0, previousComma) +
                text.slice(previousComma + 1, keyStart)) + text.slice(valueEnd)
          );
        }
        if (target.startsWith(`${path}.`) && text[valueStart] === "{") {
          return scan(valueStart + 1, path);
        }
        if (
          !inline &&
          (!table || providerPath.startsWith(`${table}.`)) &&
          path.startsWith(`${providerPath}.`)
        ) {
          dotted = {
            at: entry.end + Number(text[entry.end] === "\n"),
            key: table ? target.slice(table.length + 1) : target,
          };
        }
      }
      if (inline && text[entry.end] === "}") {
        if (!value) return text;
        const insert = firstKey ?? offset;
        const key = target.slice(table.length + 1);
        return (
          text.slice(0, insert) +
          `${key} = ${replacement}${firstKey === undefined ? "" : ", "}` +
          text.slice(insert)
        );
      }
      if (inline && text[entry.end] === ",") previousComma = entry.end;
    }
    if (dotted) {
      if (!value) return text;
      const before = text.slice(0, dotted.at);
      return (
        before +
        (before.endsWith("\n") ? "" : newline) +
        `${dotted.key} = ${replacement}${newline}` +
        text.slice(dotted.at)
      );
    }
    return undefined;
  };

  return scan(start);
};

// 从 Codex 的 TOML 配置文本中提取 base_url（支持单/双引号）
export const extractCodexBaseUrl = (
  configText: string | undefined | null,
): string | undefined => {
  try {
    const raw = typeof configText === "string" ? configText : "";
    const text = normalizeTomlText(raw);
    if (!text) return undefined;

    const lines = text.split("\n");
    const providerName = getCodexModelProviderName(text);
    const isBuiltinOpenAi = isCodexBuiltinOpenAiProviderName(providerName);
    const doc = readCodexProviderToml(raw) ?? readCodexProviderToml(text);

    if (isBuiltinOpenAi || !providerName) {
      if (
        typeof doc?.openai_base_url === "string" &&
        doc.openai_base_url.trim()
      )
        return doc.openai_base_url.trim();
      const openAiBaseUrlMatch = findTomlAssignmentInRange(
        lines,
        TOML_OPENAI_BASE_URL_PATTERN,
        0,
        getTopLevelEndIndex(lines),
      );
      if (openAiBaseUrlMatch?.value) {
        return openAiBaseUrlMatch.value;
      }
    }

    const providerValue = getCodexProviderTomlField(
      doc,
      providerName,
      "base_url",
    );
    if (providerValue) return providerValue;

    const targetSectionName = getCodexProviderSectionName(text);

    if (targetSectionName) {
      const sectionRange = getTomlSectionRange(lines, targetSectionName);
      if (sectionRange) {
        const match = findTomlAssignmentInRange(
          lines,
          TOML_BASE_URL_PATTERN,
          sectionRange.bodyStartIndex,
          sectionRange.bodyEndIndex,
          targetSectionName,
        );
        if (match?.value) {
          return match.value;
        }
      }
    }

    const topLevelMatch = findTomlAssignmentInRange(
      lines,
      TOML_BASE_URL_PATTERN,
      0,
      getTopLevelEndIndex(lines),
    );
    if (topLevelMatch?.value) {
      return topLevelMatch.value;
    }

    const fallbackAssignments = getRecoverableBaseUrlAssignments(
      findTomlAssignments(lines, TOML_BASE_URL_PATTERN),
      targetSectionName,
    );
    return fallbackAssignments.length === 1
      ? fallbackAssignments[0].value
      : undefined;
  } catch {
    return undefined;
  }
};

// 从 Codex 的 TOML 配置文本中提取 experimental_bearer_token（兼容 Mobile 模式）
export const extractCodexExperimentalBearerToken = (
  configText: string | undefined | null,
): string | undefined => {
  try {
    const raw = typeof configText === "string" ? configText : "";
    const text = normalizeTomlText(raw);
    if (!text) return undefined;
    if (getCodexModelProviderName(text) === CODEX_GCP_MODEL_PROVIDER_ID) {
      return undefined;
    }

    try {
      const parsed = parseToml(text) as Record<string, any>;
      const providerName =
        typeof parsed.model_provider === "string"
          ? parsed.model_provider.trim()
          : undefined;
      const providerToken =
        providerName &&
        isCustomCodexModelProviderId(providerName) &&
        parsed.model_providers &&
        typeof parsed.model_providers === "object" &&
        typeof parsed.model_providers[providerName]
          ?.experimental_bearer_token === "string"
          ? parsed.model_providers[
              providerName
            ].experimental_bearer_token.trim()
          : undefined;
      if (providerToken) return providerToken;
      const topLevelToken =
        typeof parsed.experimental_bearer_token === "string"
          ? parsed.experimental_bearer_token.trim()
          : undefined;
      if (topLevelToken) return topLevelToken;
    } catch {
      // Fall back to the line scanner for partially edited TOML.
    }

    const lines = text.split("\n");
    const targetSectionName = getCodexCustomProviderSectionName(text);

    if (targetSectionName) {
      const sectionRange = getTomlSectionRange(lines, targetSectionName);
      if (sectionRange) {
        const match = findTomlAssignmentInRange(
          lines,
          TOML_EXPERIMENTAL_BEARER_TOKEN_PATTERN,
          sectionRange.bodyStartIndex,
          sectionRange.bodyEndIndex,
          targetSectionName,
        );
        if (match?.value) {
          return match.value;
        }
      }
    }

    const topLevelMatch = findTomlAssignmentInRange(
      lines,
      TOML_EXPERIMENTAL_BEARER_TOKEN_PATTERN,
      0,
      getTopLevelEndIndex(lines),
    );
    return topLevelMatch?.value;
  } catch {
    return undefined;
  }
};

// 同步更新 Codex config.toml 中已有的 experimental_bearer_token
// 仅修改已存在的条目, 不主动新增——避免破坏未使用 Mobile 兼容模式的普通 third-party 配置
// token 为空时删除该行 (让用户能真正清空 API key, 而不是被 pickCodexApiKey 的 fallback 又填回去)
export const updateCodexExperimentalBearerToken = (
  configText: string,
  token: string,
): string => {
  const normalizedText = normalizeTomlText(configText);
  if (
    !normalizedText ||
    !normalizedText.includes("experimental_bearer_token") ||
    getCodexModelProviderName(normalizedText) === CODEX_GCP_MODEL_PROVIDER_ID
  ) {
    return configText;
  }

  const lines = normalizedText.split("\n");
  const targetSectionName = getCodexCustomProviderSectionName(normalizedText);

  let tokenLineIndex = -1;
  if (targetSectionName) {
    const sectionRange = getTomlSectionRange(lines, targetSectionName);
    if (sectionRange) {
      const index = findTomlLineInRange(
        lines,
        TOML_EXPERIMENTAL_BEARER_TOKEN_REPLACE_PATTERN,
        sectionRange.bodyStartIndex,
        sectionRange.bodyEndIndex,
      );
      if (index !== -1) tokenLineIndex = index;
    }
  }
  if (tokenLineIndex === -1) {
    const topLevelIndex = findTomlLineInRange(
      lines,
      TOML_EXPERIMENTAL_BEARER_TOKEN_REPLACE_PATTERN,
      0,
      getTopLevelEndIndex(lines),
    );
    if (topLevelIndex !== -1) tokenLineIndex = topLevelIndex;
  }

  if (tokenLineIndex === -1) return configText;

  const trimmed = token.trim();
  if (!trimmed) {
    lines.splice(tokenLineIndex, 1);
  } else {
    const escaped = escapeTomlBasicString(trimmed);
    const existingLine = lines[tokenLineIndex];
    lines[tokenLineIndex] = TOML_EXPERIMENTAL_BEARER_TOKEN_REPLACE_PATTERN.test(
      existingLine,
    )
      ? existingLine.replace(
          TOML_EXPERIMENTAL_BEARER_TOKEN_REPLACE_PATTERN,
          `$1"${escaped}"$2`,
        )
      : `experimental_bearer_token = "${escaped}"`;
  }
  return finalizeTomlText(lines);
};

// 从 Provider 对象中提取 Codex base_url（当 settingsConfig.config 为 TOML 字符串时）
export const getCodexBaseUrl = (
  provider: { settingsConfig?: Record<string, any> } | undefined | null,
): string | undefined => {
  try {
    const text =
      typeof provider?.settingsConfig?.config === "string"
        ? (provider as any).settingsConfig.config
        : "";
    return extractCodexBaseUrl(text);
  } catch {
    return undefined;
  }
};

// 在 Codex 的 TOML 配置文本中写入或更新 base_url 字段
export const setCodexBaseUrl = (
  configText: string,
  baseUrl: string,
): string => {
  const trimmed = baseUrl.trim();
  let normalizedText = normalizeTomlText(configText);
  const providerName = getCodexModelProviderName(normalizedText);
  const isBuiltinOpenAi = isCodexBuiltinOpenAiProviderName(providerName);
  const normalizedUrl = trimmed.replace(/\s+/g, "");
  if (providerName) {
    const edit = editInlineOrDottedCodexProviderField(
      configText,
      providerName,
      "base_url",
      isBuiltinOpenAi ? "" : normalizedUrl,
    );
    if (edit !== undefined) {
      if (!isBuiltinOpenAi) return edit;
      normalizedText = normalizeTomlText(edit);
    }
  }
  const lines = normalizedText ? normalizedText.split("\n") : [];
  const targetSectionName = getCodexProviderSectionName(normalizedText);
  const allAssignments = findTomlAssignments(lines, TOML_BASE_URL_PATTERN);
  const recoverableAssignments = getRecoverableBaseUrlAssignments(
    allAssignments,
    targetSectionName,
  );

  if (!trimmed) {
    if (!normalizedText) return normalizedText;

    if (isBuiltinOpenAi) {
      const removalIndexes = [
        ...findTomlAssignments(lines, TOML_OPENAI_BASE_URL_PATTERN)
          .filter((match) => !match.arrayTable && !match.sectionName)
          .map((match) => match.index),
        ...allAssignments
          .filter(
            (match) =>
              !match.arrayTable &&
              (!match.sectionName ||
                match.sectionName ===
                  `model_providers.${CODEX_OPENAI_MODEL_PROVIDER_ID}`),
          )
          .map((match) => match.index),
      ];
      [...new Set(removalIndexes)]
        .sort((a, b) => b - a)
        .forEach((index) => lines.splice(index, 1));
      return finalizeTomlText(lines);
    }

    if (targetSectionName) {
      const sectionRange = getTomlSectionRange(lines, targetSectionName);
      const targetMatches = sectionRange
        ? findTomlAssignmentsInRange(
            lines,
            TOML_BASE_URL_PATTERN,
            sectionRange.bodyStartIndex,
            sectionRange.bodyEndIndex,
            targetSectionName,
          )
        : [];

      if (targetMatches.length > 0) {
        for (const match of [...targetMatches].reverse()) {
          lines.splice(match.index, 1);
        }
        return finalizeTomlText(lines);
      }
    }

    if (recoverableAssignments.length === 1) {
      lines.splice(recoverableAssignments[0].index, 1);
      return finalizeTomlText(lines);
    }

    return finalizeTomlText(lines);
  }

  if (isBuiltinOpenAi) {
    const staleBaseUrlIndexes = allAssignments
      .filter(
        (match) =>
          !match.arrayTable &&
          (!match.sectionName ||
            match.sectionName ===
              `model_providers.${CODEX_OPENAI_MODEL_PROVIDER_ID}`),
      )
      .map((match) => match.index);
    [...new Set(staleBaseUrlIndexes)]
      .sort((a, b) => b - a)
      .forEach((index) => lines.splice(index, 1));

    const openAiReplacementLine = `openai_base_url = "${normalizedUrl}"`;
    const topLevelEndIndex = getTopLevelEndIndex(lines);
    const openAiBaseUrlMatch = findTomlAssignmentInRange(
      lines,
      TOML_OPENAI_BASE_URL_PATTERN,
      0,
      topLevelEndIndex,
    );
    if (openAiBaseUrlMatch) {
      lines[openAiBaseUrlMatch.index] = openAiReplacementLine;
      return finalizeTomlText(lines);
    }

    const modelProviderIndex = getTopLevelModelProviderLineIndex(lines);
    if (modelProviderIndex !== -1) {
      lines.splice(modelProviderIndex + 1, 0, openAiReplacementLine);
      return finalizeTomlText(lines);
    }

    if (lines.length === 0) {
      return `${openAiReplacementLine}\n`;
    }

    lines.splice(getTopLevelEndIndex(lines), 0, openAiReplacementLine);
    return finalizeTomlText(lines);
  }

  const replacementLine = `base_url = ${tomlBasicString(normalizedUrl)}`;

  if (targetSectionName) {
    let targetSectionRange = getTomlSectionRange(lines, targetSectionName);
    const targetMatches = targetSectionRange
      ? findTomlAssignmentsInRange(
          lines,
          TOML_BASE_URL_PATTERN,
          targetSectionRange.bodyStartIndex,
          targetSectionRange.bodyEndIndex,
          targetSectionName,
        )
      : [];

    if (targetMatches.length > 0) {
      const [firstMatch, ...duplicateMatches] = targetMatches;
      lines[firstMatch.index] = replacementLine;
      for (const match of [...duplicateMatches].reverse()) {
        lines.splice(match.index, 1);
      }
      return finalizeTomlText(lines);
    }

    if (recoverableAssignments.length === 1) {
      lines.splice(recoverableAssignments[0].index, 1);
      targetSectionRange = getTomlSectionRange(lines, targetSectionName);
    }

    if (targetSectionRange) {
      const insertIndex = getTomlSectionInsertIndex(lines, targetSectionRange);
      lines.splice(insertIndex, 0, replacementLine);
      return finalizeTomlText(lines);
    }

    if (lines.length > 0 && lines[lines.length - 1].trim() !== "") {
      lines.push("");
    }
    lines.push(`[${targetSectionName}]`, replacementLine);
    return finalizeTomlText(lines);
  }

  const topLevelEndIndex = getTopLevelEndIndex(lines);
  const topLevelMatches = findTomlAssignmentsInRange(
    lines,
    TOML_BASE_URL_PATTERN,
    0,
    topLevelEndIndex,
  );
  if (topLevelMatches.length > 0) {
    const [firstMatch, ...duplicateMatches] = topLevelMatches;
    lines[firstMatch.index] = replacementLine;
    for (const match of [...duplicateMatches].reverse()) {
      lines.splice(match.index, 1);
    }
    return finalizeTomlText(lines);
  }

  const modelProviderIndex = getTopLevelModelProviderLineIndex(lines);
  if (modelProviderIndex !== -1) {
    lines.splice(modelProviderIndex + 1, 0, replacementLine);
    return finalizeTomlText(lines);
  }

  if (lines.length === 0) {
    return `${replacementLine}\n`;
  }

  const insertIndex = topLevelEndIndex;
  lines.splice(insertIndex, 0, replacementLine);
  return finalizeTomlText(lines);
};

// ========== Codex model name utils ==========

// 顶层范围内第一个能被严格模式识别的 model 行；-1 表示没有
const findTopLevelModelLineIndex = (
  lines: string[],
  topLevelEndIndex: number,
): number => {
  const stringLines = getTomlMultilineStringLines(lines);
  for (let i = 0; i < topLevelEndIndex; i += 1) {
    if (stringLines[i]) continue;
    if (
      TOML_MODEL_DOUBLE_QUOTED_PATTERN.test(lines[i]) ||
      TOML_MODEL_SINGLE_QUOTED_PATTERN.test(lines[i])
    ) {
      return i;
    }
  }
  return -1;
};

// 从 Codex 的 TOML 配置文本中提取 model 字段（支持单/双引号；
// 双引号串按 TOML 基本字符串反转义，保证与 setCodexModelName round-trip）
export const extractCodexModelName = (
  configText: string | undefined | null,
): string | undefined => {
  try {
    const raw = typeof configText === "string" ? configText : "";
    const text = normalizeTomlText(raw);
    if (!text) return undefined;
    const lines = text.split("\n");
    const topLevelEndIndex = getTopLevelEndIndex(lines);
    const index = findTopLevelModelLineIndex(lines, topLevelEndIndex);
    if (index === -1) return undefined;
    const doubleQuoted = lines[index].match(TOML_MODEL_DOUBLE_QUOTED_PATTERN);
    if (doubleQuoted) return unescapeTomlBasicString(doubleQuoted[1]);
    return lines[index].match(TOML_MODEL_SINGLE_QUOTED_PATTERN)?.[1];
  } catch {
    return undefined;
  }
};

// 在 Codex 的 TOML 配置文本中写入或更新 model 字段
export const setCodexModelName = (
  configText: string,
  modelName: string,
): string => {
  const trimmed = modelName.trim();
  const normalizedText = normalizeTomlText(configText);
  const lines = normalizedText ? normalizedText.split("\n") : [];
  const topLevelEndIndex = getTopLevelEndIndex(lines);
  const modelLineIndex = findTopLevelModelLineIndex(lines, topLevelEndIndex);

  if (!trimmed) {
    if (!normalizedText) return normalizedText;
    if (modelLineIndex !== -1) {
      lines.splice(modelLineIndex, 1);
    }
    return finalizeTomlText(lines);
  }

  // 模型名可能来自远端 /models 响应（下拉选择），必须转义——裸插值会让
  // 含引号/控制字符的 id 破坏甚至注入 config.toml（如伪造 [mcp_servers.*]）
  const replacementLine = `model = ${tomlBasicString(trimmed)}`;
  if (modelLineIndex !== -1) {
    lines[modelLineIndex] = replacementLine;
    return finalizeTomlText(lines);
  }

  const modelProviderIndex = getTopLevelModelProviderLineIndex(lines);
  if (modelProviderIndex !== -1) {
    lines.splice(modelProviderIndex + 1, 0, replacementLine);
    return finalizeTomlText(lines);
  }

  if (lines.length === 0) {
    return `${replacementLine}\n`;
  }

  lines.splice(topLevelEndIndex, 0, replacementLine);
  return finalizeTomlText(lines);
};

// ========== Codex top-level integer field utils ==========

const tomlTopLevelIntPattern = (field: string) =>
  new RegExp(`^\\s*${field}\\s*=\\s*(\\d+)\\s*(?:#.*)?$`);

const findTopLevelIntMatch = (
  lines: string[],
  fieldName: string,
  topLevelEndIndex: number,
): { index: number; value: number } | undefined => {
  const pattern = tomlTopLevelIntPattern(fieldName);
  const stringLines = getTomlMultilineStringLines(lines);
  for (let i = 0; i < topLevelEndIndex; i += 1) {
    if (stringLines[i]) continue;
    const m = lines[i].match(pattern);
    if (m) {
      return { index: i, value: Number(m[1]) };
    }
  }
  return undefined;
};

// 从 Codex TOML 配置中提取顶级整数字段
export const extractCodexTopLevelInt = (
  configText: string | undefined | null,
  fieldName: string,
): number | undefined => {
  try {
    const raw = typeof configText === "string" ? configText : "";
    const text = normalizeTomlText(raw);
    if (!text) return undefined;
    const lines = text.split("\n");
    return findTopLevelIntMatch(lines, fieldName, getTopLevelEndIndex(lines))
      ?.value;
  } catch {
    return undefined;
  }
};

// 在 Codex TOML 配置中设置或更新顶级整数字段
export const setCodexTopLevelInt = (
  configText: string,
  fieldName: string,
  value: number,
): string => {
  const normalizedText = normalizeTomlText(configText);
  const lines = normalizedText ? normalizedText.split("\n") : [];
  const topLevelEndIndex = getTopLevelEndIndex(lines);
  const existing = findTopLevelIntMatch(lines, fieldName, topLevelEndIndex);
  const replacementLine = `${fieldName} = ${value}`;

  if (existing) {
    lines[existing.index] = replacementLine;
    return finalizeTomlText(lines);
  }

  // 插入位置：顶级区域末尾（section header 之前）
  if (lines.length === 0) {
    return `${replacementLine}\n`;
  }

  lines.splice(topLevelEndIndex, 0, replacementLine);
  return finalizeTomlText(lines);
};

// 从 Codex TOML 配置中移除顶级字段行
export const removeCodexTopLevelField = (
  configText: string,
  fieldName: string,
): string => {
  const normalizedText = normalizeTomlText(configText);
  if (!normalizedText) return normalizedText;
  const lines = normalizedText.split("\n");
  const escapedField = fieldName.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const assignment = new RegExp(
    `^\\s*(?:${escapedField}|"${escapedField}"|'${escapedField}')\\s*=`,
  );
  // Parse only to verify ownership; never stringify and lose comments/key order.
  // A matching line can be nested or merely text inside a multiline string.
  try {
    const parsed = parseToml(normalizedText);
    if (!Object.prototype.hasOwnProperty.call(parsed, fieldName)) {
      return normalizedText;
    }
    for (let index = 0; index < lines.length; index += 1) {
      if (!assignment.test(lines[index])) continue;
      const candidate = lines.filter((_, lineIndex) => lineIndex !== index);
      try {
        const remaining = parseToml(candidate.join("\n"));
        if (!Object.prototype.hasOwnProperty.call(remaining, fieldName)) {
          return candidate.join("\n");
        }
      } catch {
        // Removing only the opening line of a multiline value is not safe.
      }
    }
  } catch {
    // Preserve invalid drafts rather than guessing which text owns the field.
  }
  return normalizedText;
};
