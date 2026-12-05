export const PROVIDERS: Record<string, { name: string; protocol: string; tone: string }> = {
  AnthropicMessages: { name: 'Anthropic', protocol: 'Messages API', tone: 'anthropic' },
  OpenAiResponses: { name: 'OpenAI', protocol: 'Responses API', tone: 'openai' },
  OpenAiChatCompletions: { name: 'OpenAI', protocol: 'Chat Completions', tone: 'openai' },
  LlmGeneric: { name: 'LLM', protocol: '通用协议', tone: 'generic' },
  Gemini: { name: 'Gemini', protocol: 'Gemini API', tone: 'gemini' },
  Unknown: { name: 'Unknown', protocol: '未识别协议', tone: 'unknown' },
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
