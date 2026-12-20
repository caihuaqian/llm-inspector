import i18n, { normalizeLocale } from './i18n'

/** 后端占位值（SQLite / API 约定的原始字符串，展示层通过 modelLabel 翻译） */
export const UNRECORDED_MODEL_KEY = '未记录模型'

export const PROVIDERS: Record<string, { name: string; protocol: string; tone: string }> = {
  AnthropicMessages: { name: 'Anthropic', protocol: 'Messages', tone: 'anthropic' },
  OpenAiResponses: { name: 'OpenAI', protocol: 'Responses', tone: 'openai' },
  OpenAiChatCompletions: { name: 'OpenAI', protocol: 'Chat Completions', tone: 'openai' },
  LlmGeneric: { name: 'LLM', protocol: 'pending', tone: 'generic' },
  Gemini: { name: 'Gemini', protocol: 'generateContent', tone: 'gemini' },
  Unknown: { name: 'Unknown', protocol: 'unknown', tone: 'unknown' },
  // 100 号：方言的行——库里存的供应商名是方言自己声明的（网页版 Gemini 存的是 google）
  WebGemini: { name: 'Gemini', protocol: 'Web', tone: 'gemini' },
  google: { name: 'Gemini', protocol: 'Web', tone: 'gemini' },
  'openai-web': { name: 'ChatGPT', protocol: 'Web', tone: 'openai' },
}

/** 100 号：调用的传输形态，取自请求侧小参数（LisHead.transport）。
 * 老数据没有这个字段，返回 null，界面不显示标签。 */
export function transportInfo(
  detail: Pick<import('./types').CallDetail, 'request_head_json'>,
): { label: string; color: string } | null {
  let transport: unknown
  try {
    transport = JSON.parse(detail.request_head_json ?? '').transport
  } catch {
    return null
  }
  if (transport === 'ws') return { label: 'WS', color: 'purple' }
  if (transport === 'sse') return { label: 'SSE', color: 'geekblue' }
  if (transport === 'http') return { label: 'HTTP', color: 'default' }
  return null
}

/** 42 号：stop_reason 统一状态（展示层映射；数据库存原值）。
 * 返回 { label, kind }：kind ∈ done|tool|length|interrupted|pending，供样式分发。 */
export function stopReasonLabel(
  raw: string | null | undefined,
  completeness?: string,
): { label: string; kind: string } {
  const v = (raw ?? '').trim()
  if (!v) {
    if (completeness === 'Pending') return { label: i18n.t('stopReason.pending'), kind: 'pending' }
    if (completeness === 'Complete') return { label: i18n.t('stopReason.interrupted'), kind: 'interrupted' }
    return { label: i18n.t('common.none'), kind: 'pending' }
  }
  if (/^(tool_use|tool_calls|function_call)$/i.test(v)) return { label: i18n.t('stopReason.tool'), kind: 'tool' }
  if (/^(max_tokens|maxtokens|length|incomplete)$/i.test(v)) return { label: i18n.t('stopReason.length'), kind: 'length' }
  if (/^(interrupted)$/i.test(v)) return { label: i18n.t('stopReason.interrupted'), kind: 'interrupted' }
  // done / end_turn / completed / stop / STOP / stop_sequence / idle / superseded → 已完成
  if (/^(end_turn|completed|stop|stop_sequence|done|idle|superseded)$/i.test(v)) {
    return { label: i18n.t('stopReason.done'), kind: 'done' }
  }
  return { label: v, kind: 'done' } // 未知原生值原样展示
}

export function providerInfo(provider: string) {
  const base = PROVIDERS[provider] ?? { name: provider, protocol: provider, tone: 'generic' }
  if (provider === 'LlmGeneric') return { ...base, protocol: i18n.t('protocol.pendingProtocol') }
  if (provider === 'Unknown') return { ...base, protocol: i18n.t('protocol.unknownProtocol') }
  return base
}

/** 统计筛选器 / 汇总表 / 图例用的区分性协议名（避免把 Responses 与 Chat 都压成 "OpenAI"，
 *  并把网页方言标出来）。 */
export function protocolLabel(provider: string): string {
  switch (provider) {
    case 'AnthropicMessages': return 'Anthropic Messages'
    case 'OpenAiResponses': return 'OpenAI Responses'
    case 'OpenAiChatCompletions': return 'OpenAI Chat'
    case 'Gemini': return 'Gemini API'
    case 'WebGemini':
    case 'google': return i18n.t('protocol.geminiWebDialect')
    case 'openai-web': return i18n.t('protocol.chatgptWebDialect')
    case 'LlmGeneric': return i18n.t('protocol.genericLabel')
    default: {
      const info = providerInfo(provider)
      return info.name === info.protocol ? info.name : `${info.name} ${info.protocol}`
    }
  }
}

export function modelLabel(model: string): string {
  return model === UNRECORDED_MODEL_KEY ? i18n.t('common.unrecordedModel') : model
}

export function fmtTokens(n?: number): string {
  // 全函数：undefined/NaN 一律按 0（字段缺失不炸页面——67 号前后端窗口期教训）
  const v = Number(n) || 0
  if (v >= 1_000_000_000) return (v / 1_000_000_000).toFixed(2) + 'B'
  if (v >= 1_000_000) return (v / 1_000_000).toFixed(1) + 'M'
  if (v >= 1_000) return (v / 1_000).toFixed(1) + 'k'
  return v.toLocaleString()
}

export function currentIntlLocale(): string {
  return normalizeLocale(i18n.resolvedLanguage ?? i18n.language)
}

export function timeLabel(ms: number): string {
  return new Date(ms).toLocaleTimeString(currentIntlLocale(), { hour12: false })
}

export function dateLabel(ms: number): string {
  return new Date(ms).toLocaleDateString(currentIntlLocale(), { month: '2-digit', day: '2-digit' })
}

export function durationLabel(ms: number): string {
  if (!ms) return '—'
  return ms < 1000 ? `${Math.round(ms)} ms` : `${(ms / 1000).toFixed(1)} s`
}

export function processLabel(name: string | null): string {
  return name?.split(/[\\/]/).pop() || i18n.t('common.unidentifiedProcess')
}
