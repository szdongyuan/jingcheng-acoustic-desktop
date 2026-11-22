import { dictionary } from './analysisData';

export type ToolchainDraft = {
  toolchain_id: string;
  display_name: string;
  version: string;
  entrypoint: string;
  package_dir: string;
  protocol_version: string;
  execution_mode: string;
  default_timeout_ms: string;
  decision_threshold: string;
  params_json: string;
  enabled: boolean;
  description: string;
};

export type ToolchainStatus = { revision: string; linkedCount: number; draft: ToolchainDraft };

export function readToolchainStatus(value: unknown, id: string): ToolchainStatus | null {
  const status = dictionary(value);
  const tool = dictionary(status?.toolchain);
  if (!status || !tool || status.toolchain_id !== id || tool.toolchain_id !== id
    || typeof status.revision !== 'string' || !status.revision
    || typeof status.linked_count !== 'number' || !Number.isSafeInteger(status.linked_count) || status.linked_count < 0) return null;
  const { display_name, version, entrypoint, package_dir, protocol_version, execution_mode,
    default_timeout_ms, params_json, enabled, description } = tool;
  if (typeof display_name !== 'string' || typeof version !== 'string' || typeof entrypoint !== 'string'
    || typeof package_dir !== 'string' || typeof execution_mode !== 'string' || typeof params_json !== 'string'
    || typeof description !== 'string' || typeof enabled !== 'boolean'
    || !Number.isInteger(protocol_version) || !Number.isInteger(default_timeout_ms)) return null;
  let threshold = '';
  let otherParams = params_json;
  try {
    const params = dictionary(JSON.parse(params_json));
    if (params && Object.hasOwn(params, 'decision_threshold')) {
      const { decision_threshold: savedThreshold, ...rest } = params;
      threshold = savedThreshold == null ? '' : JSON.stringify(savedThreshold);
      otherParams = JSON.stringify(rest, null, 2);
    }
  } catch { /* Keep malformed text available for correction. */ }
  return { revision: status.revision, linkedCount: status.linked_count, draft: {
    toolchain_id: id, display_name, version, entrypoint, package_dir, protocol_version: String(protocol_version),
    execution_mode, default_timeout_ms: String(default_timeout_ms), decision_threshold: threshold,
    params_json: otherParams, enabled, description,
  } };
}

export function newToolchainDraft(): ToolchainDraft {
  const bytes = window.crypto.getRandomValues(new Uint8Array(16));
  const id = Array.from(bytes, byte => byte.toString(16).padStart(2, '0')).join('');
  return { toolchain_id: `ai-${id}`, display_name: '', version: '', entrypoint: '', package_dir: '',
    protocol_version: '1', execution_mode: 'resident_process', default_timeout_ms: '30000', decision_threshold: '', params_json: '{}',
    enabled: true, description: '' };
}

export function toolchainRecipe(draft: ToolchainDraft, originalId?: string) {
  const toolchain_id = originalId ?? draft.toolchain_id.trim();
  if (!toolchain_id || !draft.display_name.trim() || !draft.entrypoint.trim() || !draft.package_dir.trim()) {
    throw new Error('请填写工具链 ID、显示名称、入口命令和 AI 包目录。');
  }
  const protocol_version = Number(draft.protocol_version);
  if (protocol_version !== 1 || !['oneshot_process', 'resident_process'].includes(draft.execution_mode)) {
    throw new Error('请选择支持的执行模式和协议版本 1。');
  }
  const default_timeout_ms = Number(draft.default_timeout_ms);
  if (!Number.isInteger(default_timeout_ms) || default_timeout_ms < 1 || default_timeout_ms > 2_147_483_647) {
    throw new Error('默认超时须为 1–2147483647 毫秒。');
  }
  const { decision_threshold, ...fields } = draft;
  let params_json = fields.params_json.trim() ? fields.params_json : '{}';
  let params: Record<string, unknown> | null;
  try {
    params = dictionary(JSON.parse(params_json));
  } catch {
    throw new Error('参数必须是有效的 JSON 对象。');
  }
  if (!params) throw new Error('参数必须是有效的 JSON 对象。');
  if (Object.hasOwn(params, 'decision_threshold')) throw new Error('请在合格分数阈值栏设置 decision_threshold。');
  const threshold = decision_threshold.trim();
  if (threshold) {
    const value = Number(threshold);
    if (!/^[+-]?(?:\d+(?:\.\d*)?|\.\d+)(?:e[+-]?\d+)?$/i.test(threshold)
      || !Number.isFinite(value) || value < 0 || value > 1) {
      throw new Error('合格分数阈值须为 0 到 1 之间的数值。');
    }
    params_json = JSON.stringify({ ...params, decision_threshold: value });
  }
  return { ...fields, toolchain_id, protocol_version, default_timeout_ms, params_json };
}
