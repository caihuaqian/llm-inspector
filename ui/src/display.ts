export const PROVIDERS: Record<string, { name: string; protocol: string; tone: string }> = {
  AnthropicMessages: { name: 'Anthropic', protocol: 'Messages', tone: 'anthropic' },
  OpenAiResponses: { name: 'OpenAI', protocol: 'Responses', tone: 'openai' },
  OpenAiChatCompletions: { name: 'OpenAI', protocol: 'Chat Completions', tone: 'openai' },
  LlmGeneric: { name: 'LLM', protocol: '待定协议', tone: 'generic' },
  Gemini: { name: 'Gemini', protocol: 'generateContent', tone: 'gemini' },
  Unknown: { name: 'Unknown', protocol: '未识别协议', tone: 'unknown' },
}

/** 42 号：stop_reason 统一状态（展示层映射；数据库存原值）。
 * 返回 { label, kind }：kind ∈ done|tool|length|interrupted|pending，供样式分发。 */
export function stopReasonLabel(
  raw: string | null | undefined,
  completeness?: string,
): { label: string; kind: string } {
  const v = (raw ?? '').trim()
  if (!v) {
    if (completeness === 'Pending') return { label: '未完成', kind: 'pending' }
    if (completeness === 'Complete') return { label: '中断', kind: 'interrupted' }
    return { label: '—', kind: 'pending' }
  }
  if (/^(tool_use|tool_calls|function_call)$/i.test(v)) return { label: '工具调用', kind: 'tool' }
  if (/^(max_tokens|maxtokens|length|incomplete)$/i.test(v)) return { label: '长度截断', kind: 'length' }
  if (/^(interrupted)$/i.test(v)) return { label: '中断', kind: 'interrupted' }
  // done / end_turn / completed / stop / STOP / stop_sequence / idle / superseded → 已完成
  if (/^(end_turn|completed|stop|stop_sequence|done|idle|superseded)$/i.test(v)) {
    return { label: '已完成', kind: 'done' }
  }
  return { label: v, kind: 'done' } // 未知原生值原样展示
}

export function providerInfo(provider: string) {
  return PROVIDERS[provider] ?? { name: provider, protocol: provider, tone: 'generic' }
}

export function fmtTokens(n: number): string {
  if (n >= 1_000_000) return (n / 1_000_000).toFixed(1) + 'M'
  if (n >= 1_000) return (n / 1_000).toFixed(1) + 'k'
  return n.toLocaleString()
}

export function timeLabel(ms: number): string {
  return new Date(ms).toLocaleTimeString('zh-CN', { hour12: false })
}

export function dateLabel(ms: number): string {
  return new Date(ms).toLocaleDateString('zh-CN', { month: '2-digit', day: '2-digit' })
}

export function durationLabel(ms: number): string {
  if (!ms) return '—'
  return ms < 1000 ? `${Math.round(ms)} ms` : `${(ms / 1000).toFixed(1)} s`
}

export function processLabel(name: string | null): string {
  return name?.split(/[\\/]/).pop() || '未识别进程'
}
