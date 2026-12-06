import { useMemo, useState } from 'react'
import { Button, Empty, Input, Tag } from 'antd'
import { CopyOutlined, SearchOutlined } from '@ant-design/icons'
import type { CallDetail } from './types'

/**
 * 47 号 A：调用详情「内容」页签——先读内容、再看 JSON。
 * 按请求字段分区（System / Messages / Tools / Response）；响应侧复用后端
 * 已保存的重构 snapshot，不在浏览器再造流式解析器。未知结构回退 JSON。
 * 「上下文 Messages」是请求实际携带的内容（含工具往返），不是聊天记录。
 */

interface Block {
  kind: 'text' | 'thinking' | 'tool_call' | 'tool_result' | 'unknown'
  text: string
  /** tool_call: 名称+参数；tool_result: 关联 id 等 */
  meta?: string
}

interface Msg {
  role: string
  blocks: Block[]
}

const LONG = 400 // 超过此长度默认折叠（避免一次展开上千条上下文）

function blockFromContentPart(part: unknown): Block {
  if (typeof part === 'string') return { kind: 'text', text: part }
  if (part && typeof part === 'object') {
    const p = part as Record<string, unknown>
    const t = String(p.type ?? '')
    if (t === 'text' || t === 'input_text' || t === 'output_text') {
      return { kind: 'text', text: str(p.text) }
    }
    if (t === 'thinking' || t === 'redacted_thinking' || t === 'reasoning') {
      return { kind: 'thinking', text: str(p.thinking ?? p.text ?? '') }
    }
    if (t === 'tool_use') {
      return { kind: 'tool_call', meta: `id=${str(p.id)} name=${str(p.name)}`, text: pretty(p.input) }
    }
    if (t === 'function_call') {
      return { kind: 'tool_call', meta: `call_id=${str(p.call_id)} name=${str(p.name)}`, text: str(p.arguments) }
    }
    if (t === 'tool_result') {
      return { kind: 'tool_result', meta: `tool_use_id=${str(p.tool_use_id)}`, text: contentToText(p.content) }
    }
    if (t === 'function_call_output') {
      return { kind: 'tool_result', meta: `call_id=${str(p.call_id)}`, text: str(p.output) }
    }
    if (t === 'functionResponse') {
      return { kind: 'tool_result', meta: 'functionResponse', text: pretty(p.response) }
    }
    if (t === 'functionCall') {
      return { kind: 'tool_call', meta: `name=${str(p.name)}`, text: pretty(p.args) }
    }
    if (t === 'input_image' || t === 'image_url' || t === 'inline_data') {
      return { kind: 'unknown', text: '[图片输入]', meta: t }
    }
  }
  return { kind: 'unknown', text: pretty(part) }
}

function contentToText(content: unknown): string {
  if (typeof content === 'string') return content
  if (Array.isArray(content)) return content.map(blockFromContentPart).map((b) => b.text).join('\n')
  return pretty(content)
}

function partsOf(content: unknown): Block[] {
  if (typeof content === 'string') return [{ kind: 'text', text: content }]
  if (Array.isArray(content)) return content.map(blockFromContentPart)
  if (content && typeof content === 'object') return [blockFromContentPart(content)]
  if (content == null) return []
  return [{ kind: 'text', text: String(content) }]
}

/** 请求侧 → 语义消息列表（按请求实际顺序；工具往返按真实角色标识） */
function extractMessages(provider: string, req: Record<string, unknown>): Msg[] {
  const out: Msg[] = []
  const push = (role: string, blocks: Block[]) => { if (blocks.some((b) => b.text)) out.push({ role, blocks }) }

  if (provider === 'AnthropicMessages') {
    for (const m of arr(req.messages)) {
      const role = str((m as Record<string, unknown>).role)
      push(role, partsOf((m as Record<string, unknown>).content))
    }
  } else if (provider === 'OpenAiResponses') {
    for (const item of arr(req.input)) {
      const it = item as Record<string, unknown>
      const t = str(it.type)
      if (t === 'message' || t === 'output_message' || (t === '' && it.content)) {
        push(str(it.role), partsOf(it.content))
      } else if (t === 'function_call') {
        push('tool（模型发起）', [blockFromContentPart(it)])
      } else if (t === 'function_call_output') {
        push('tool（结果）', [blockFromContentPart(it)])
      } else if (t === 'reasoning') {
        push('thinking', [{ kind: 'thinking', text: contentToText(it.summary) || str(it.text) }])
      }
    }
  } else if (provider === 'OpenAiChatCompletions') {
    for (const m of arr(req.messages)) {
      const msg = m as Record<string, unknown>
      const blocks = partsOf(msg.content)
      for (const tc of arr(msg.tool_calls)) {
        const fn = (tc as Record<string, unknown>).function as Record<string, unknown> | undefined
        blocks.push({
          kind: 'tool_call',
          meta: `id=${str((tc as Record<string, unknown>).id)} name=${str(fn?.name)}`,
          text: str(fn?.arguments),
        })
      }
      push(str(msg.role), blocks)
    }
  } else if (provider === 'Gemini' || provider === 'LlmGeneric') {
    for (const c of arr(req.contents)) {
      const cc = c as Record<string, unknown>
      push(str(cc.role) === 'model' ? 'assistant' : str(cc.role) || 'user', partsOf(cc.parts))
    }
  }
  return out
}

function extractSystem(provider: string, req: Record<string, unknown>): string {
  if (provider === 'AnthropicMessages') {
    const s = req.system
    if (typeof s === 'string') return s
    return contentToText(s)
  }
  if (provider === 'OpenAiResponses') return str(req.instructions)
  if (provider === 'Gemini' || provider === 'LlmGeneric') {
    const si = req.systemInstruction ?? req.system_instruction
    if (!si) return ''
    if (typeof si === 'string') return si
    return contentToText((si as Record<string, unknown>).parts)
  }
  // Chat Completions：system/developer 角色消息（显示在 Messages 中，这里不抽）
  return ''
}

interface ToolDef { name: string; description: string; schema: unknown }

function extractTools(provider: string, req: Record<string, unknown>): ToolDef[] {
  const out: ToolDef[] = []
  for (const t of arr(req.tools)) {
    const tool = t as Record<string, unknown>
    if (provider === 'OpenAiChatCompletions' && tool.function) {
      const fn = tool.function as Record<string, unknown>
      out.push({ name: str(fn.name), description: str(fn.description), schema: fn.parameters })
    } else if (str(tool.type) === 'function' && tool.name) {
      // Responses / codex 形态
      out.push({ name: str(tool.name), description: str(tool.description), schema: tool.parameters })
    } else if (tool.name || tool.input_schema) {
      // Anthropic 形态
      out.push({ name: str(tool.name), description: str(tool.description), schema: tool.input_schema ?? tool.parameters })
    } else if (tool.functionDeclarations) {
      for (const d of arr(tool.functionDeclarations)) {
        const dd = d as Record<string, unknown>
        out.push({ name: str(dd.name), description: str(dd.description), schema: dd.parameters })
      }
    }
  }
  return out
}

/** 响应 snapshot → 展示块（后端已重构的 JSON；不猜没有的内容） */
function extractResponse(provider: string, resp: Record<string, unknown>): Block[] {
  const out: Block[] = []
  if (provider === 'AnthropicMessages') {
    for (const c of arr(resp.content)) out.push(blockFromContentPart(c))
  } else if (provider === 'OpenAiResponses') {
    for (const item of arr(resp.output)) {
      const it = item as Record<string, unknown>
      const t = str(it.type)
      if (t === 'message') {
        for (const c of arr(it.content)) out.push(blockFromContentPart(c))
      } else if (t === 'reasoning') {
        out.push({ kind: 'thinking', text: contentToText(it.summary) })
      } else if (t === 'function_call') {
        out.push(blockFromContentPart(it))
      }
    }
    // 兜底：output 为空但有顶层 text
    if (out.length === 0 && resp.text) out.push({ kind: 'text', text: str(resp.text) })
  } else if (provider === 'OpenAiChatCompletions') {
    for (const ch of arr(resp.choices)) {
      const msg = (ch as Record<string, unknown>).message as Record<string, unknown> | undefined
      if (!msg) continue
      out.push(...partsOf(msg.content))
      for (const tc of arr(msg.tool_calls)) out.push(blockFromContentPart(tc))
    }
  } else if (provider === 'Gemini' || provider === 'LlmGeneric') {
    for (const cand of arr(resp.candidates)) {
      const parts = (cand as Record<string, unknown>).content
      if (parts) out.push(...partsOf((parts as Record<string, unknown>).parts ?? parts))
    }
    if (out.length === 0 && resp._text) out.push({ kind: 'text', text: str(resp._text) })
  }
  return out
}

// ――― 小工具 ―――
const str = (v: unknown): string => (typeof v === 'string' ? v : v == null ? '' : String(v))
const arr = (v: unknown): unknown[] => (Array.isArray(v) ? v : [])
const pretty = (v: unknown): string =>
  typeof v === 'string' ? v : (() => { try { return JSON.stringify(v, null, 2) ?? '' } catch { return String(v) } })()

function CopyButton({ text }: { text: string }) {
  return <Button type="text" size="small" icon={<CopyOutlined />} title="复制"
    onClick={() => void navigator.clipboard?.writeText(text).catch(() => {})} />
}

function LongText({ text }: { text: string }) {
  const [open, setOpen] = useState(false)
  const fold = !open && text.length > LONG
  return (
    <div className="cc-text">
      <pre className="cc-pre">{fold ? text.slice(0, LONG) + '…' : text}</pre>
      {text.length > LONG && (
        <Button type="link" size="small" onClick={() => setOpen(!open)}>{open ? '收起' : `展开全文（${text.length} 字符）`}</Button>
      )}
    </div>
  )
}

function BlockView({ b }: { b: Block }) {
  const tone = b.kind === 'thinking' ? 'think' : b.kind === 'tool_call' ? 'call' : b.kind === 'tool_result' ? 'result' : ''
  return (
    <div className={`cc-block ${tone}`}>
      {b.kind !== 'text' && <div className="cc-block-tag">
        <Tag bordered={false}>{b.kind === 'thinking' ? '思考' : b.kind === 'tool_call' ? '工具调用' : b.kind === 'tool_result' ? '工具结果' : '数据'}</Tag>
        {b.meta && <span className="cc-meta mono">{b.meta}</span>}
      </div>}
      <LongText text={b.text || '（空）'} />
    </div>
  )
}

function Section({ title, count, copy, children, defaultOpen = true }: {
  title: string; count?: number; copy?: string; children: React.ReactNode; defaultOpen?: boolean
}) {
  const [open, setOpen] = useState(defaultOpen)
  return (
    <section className="cc-section">
      <header className="cc-section-head">
        <button className="cc-section-toggle" onClick={() => setOpen(!open)}>
          <span className={`cc-chevron ${open ? 'open' : ''}`}>▸</span>{title}
          {count !== undefined && <span className="cc-count">{count}</span>}
        </button>
        {copy && copy.length > 0 && <CopyButton text={copy} />}
      </header>
      {open && children}
    </section>
  )
}

const ROLE_LABEL: Record<string, string> = {
  user: '用户', assistant: '助手', system: '系统', developer: '开发者',
  tool: '工具', model: '助手',
}

export function CallContentView({ detail, request, response }: {
  detail: CallDetail; request: string; response: string
}) {
  const [needle, setNeedle] = useState('')
  const parsed = useMemo(() => {
    let req: Record<string, unknown> | null = null
    let resp: Record<string, unknown> | null = null
    try { const v = JSON.parse(request); if (v && typeof v === 'object' && !Array.isArray(v)) req = v } catch { /* 非对象/非 JSON */ }
    try { const v = JSON.parse(response); if (v && typeof v === 'object' && !Array.isArray(v)) resp = v } catch { /* 同上 */ }
    return { req, resp }
  }, [request, response])

  if (!parsed.req) {
    return <Empty description="请求体缺失或不是 JSON 对象——请切到「请求 JSON」查看原始数据。" image={Empty.PRESENTED_IMAGE_SIMPLE} />
  }
  const provider = detail.provider
  // agy/cloudcode 信封：顶层 {request: {contents, ...}}——内层才是 Gemini 载体
  const envelope = (provider === 'Gemini' || provider === 'LlmGeneric')
    && parsed.req && typeof (parsed.req as Record<string, unknown>).request === 'object'
    && !Array.isArray((parsed.req as Record<string, unknown>).request)
    ? (parsed.req as Record<string, unknown>).request as Record<string, unknown>
    : null
  const req = (envelope ?? parsed.req) as Record<string, unknown>
  const system = extractSystem(provider, req)
  const messages = extractMessages(provider, req)
  const tools = extractTools(provider, req)
  const respBlocks = parsed.resp ? extractResponse(provider, parsed.resp as Record<string, unknown>) : []

  const n = needle.trim().toLowerCase()
  const shown = n
    ? messages.filter((m) => m.blocks.some((b) => b.text.toLowerCase().includes(n)))
    : messages
  const matched = shown.reduce((a, m) => a + m.blocks.filter((b) => b.text.toLowerCase().includes(n)).length, 0)

  return (
    <div className="cc-root">
      <div className="cc-search">
        <Input prefix={<SearchOutlined />} allowClear placeholder="在本详情的内容中搜索…" value={needle}
          onChange={(e) => setNeedle(e.target.value)} />
        {n && <span className="cc-search-note">{matched > 0 ? `命中 ${matched} 处（未命中的消息已隐藏）` : '无命中'}</span>}
      </div>

      {system && (
        <Section title={provider === 'OpenAiResponses' ? 'Instructions' : 'System'} copy={system}>
          <LongText text={system} />
        </Section>
      )}

      <Section title="上下文 Messages" count={messages.length} copy={JSON.stringify(messages, null, 2)}
        defaultOpen={messages.length <= 200}>
        {messages.length > 200 && <p className="cc-hint">上下文很长（{messages.length} 条）——默认折叠，展开请谨慎。</p>}
        {shown.length === 0 && n ? <p className="cc-hint">无匹配消息。</p> : shown.map((m, i) => (
          <div key={i} className="cc-msg">
            <div className="cc-msg-head"><Tag bordered={false} className={`role-${m.role}`}>{ROLE_LABEL[m.role] ?? m.role}</Tag></div>
            {m.blocks.map((b, j) => <BlockView key={j} b={b} />)}
          </div>
        ))}
      </Section>

      {tools.length > 0 && (
        <Section title="Tools（工具定义）" count={tools.length} copy={JSON.stringify(tools, null, 2)} defaultOpen={false}>
          {tools.map((t, i) => (
            <div key={i} className="cc-tool">
              <div className="cc-tool-name mono">{t.name || '（未命名）'}</div>
              {t.description && <p className="cc-tool-desc">{t.description}</p>}
              {t.schema != null && <details><summary>参数 schema</summary><pre className="cc-pre">{pretty(t.schema)}</pre></details>}
            </div>
          ))}
        </Section>
      )}

      <Section title="Response（模型输出）" count={respBlocks.length} copy={JSON.stringify(respBlocks, null, 2)}>
        {respBlocks.length === 0
          ? <p className="cc-hint">响应未解析出结构化内容（可能未保存或解析失败）——请切到「响应 JSON」核对。</p>
          : respBlocks.map((b, i) => <BlockView key={i} b={b} />)}
      </Section>
    </div>
  )
}
