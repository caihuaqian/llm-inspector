export interface CallRow {
  id: number
  flow_id: number
  source?: string | null
  ts_ms: number
  pid: number | null
  process_name: string | null
  provider: string
  model: string
  input_tokens: number
  output_tokens: number
  cache_read: number
  cache_write: number
  stop_reason: string | null
  parser_errors: number
  completeness: string
  duration_ms: number
  /** 146 号 L3：流式首字、思考后正文首字、中断归因、连接复用与线上字节（存量记录为空） */
  ttft_ms?: number | null
  first_output_ms?: number | null
  abort_source?: string | null
  conn_reused?: boolean | null
  connect_ms?: number | null
  wire_req_bytes?: number | null
  wire_resp_bytes?: number | null
}

export interface CallDetail extends CallRow {
  destination: string | null
  cache_read_in_input: boolean
  content_preview: string | null
  request_blob_ref: string | null
  response_blob_ref: string | null
  raw_events_ref: string | null
  /** v6：每请求小参数（LisHead JSON——「请求」页签展示） */
  request_head_json?: string | null
  /** 100 号：协议级会话标识——这条记录属于哪个对话 */
  session_ref?: string | null
  /** 100 号：本次响应的标识 */
  response_ref?: string | null
}

export interface ProviderSummary {
  provider: string
  calls: number
  input_tokens: number
  output_tokens: number
  cache_read: number
  avg_duration_ms: number
  /** 逐行缓存命中率分母（老 serve 未返回时前端按协议口径兜底） */
  hit_denom?: number
}

/** 47 号 B：模型汇总行（表 + CSV）。hit_denom = 命中率逐行分母（与卡片同口径）。 */
export interface ModelSummary {
  model: string
  providers: string
  calls: number
  input_tokens: number
  output_tokens: number
  cache_read: number
  avg_duration_ms: number
  hit_denom: number
}

/** 44 号：统一范围统计（47 号：series = provider 或 model 维度）。 */
export interface RangeStats {
  bucket: string
  from_ms: number
  to_ms: number
  timezone: string
  totals: { calls: number; input_tokens: number; output_tokens: number; cache_read: number }
  rows: { bucket: string; series: string; calls: number; input_tokens: number; output_tokens: number; cache_read: number }[]
}

export { type DeltaItem, type PrevPointer, type CallContent } from './api'

/** 47 号 B：/api/model-summary 响应。 */
export interface ModelSummaryResp {
  rows: ModelSummary[]
  cache_hit: { num: number; denom: number }
}

/** 53 号：监听规则（结构化；旧字符串形态 = 路径子串） */
export type RuleMode = 'name' | 'path' | 'cmdline' | 'pid'
export interface FilterRule {
  mode: RuleMode
  value: string
  exclude?: boolean
}
export type FilterSpec = string | FilterRule

/** 47 号 / 48 号：运行配置（#settings 页）。 */
export interface RuntimeConfig {
  version: number
  filters: FilterSpec[]
  unknown: 'sample' | 'full' | 'off'
  redact: boolean
  record_host: string
  /** 107 号：兼容字段，服务端不再写出（方言开关在 routes.json 里） */
  plugins?: { id: string; enabled: boolean; reload_token: number }[]
}

export interface RuntimeConfigResp {
  /** 89 号：捕获后端平台（"macos" | "linux" | "windows"；老 serve 未报告 = undefined → 按 mac 呈现） */
  platform?: string
  saved: RuntimeConfig | null
  applied: {
    version: number
    applied_at: number
    filters: string[]
    unknown: string
    redact: boolean
    record_host: string
  } | null
}

/** 107 号：协议分流路由表（routes.json）。哪个 URL 归哪个协议、哪个 JS 方言，只由它决定。 */
export interface RouteMatch {
  /** 忽略大小写，去掉默认端口后精确相等；空 = 任意域名 */
  hosts?: string[]
  /** 忽略大小写；空 = 任意方法 */
  methods?: string[]
  /** 去掉查询串和末尾 `/` 后精确相等 */
  path?: string
  /** 去掉查询串后以前缀开头 */
  path_prefix?: string
  /** 去掉查询串和末尾 `/` 后任一结尾 */
  path_suffix?: string[]
  /** 去掉查询串后任一包含 */
  path_contains?: string[]
}

/** "ignore" | "auto" | "dialect:<文件名>" | 标准协议名 | 标准协议名数组 */
export type RouteTarget = string | string[]

export interface RouteRule {
  id: string
  /** 全系统唯一的路由与方言启停开关 */
  enabled: boolean
  note?: string
  match: RouteMatch
  target: RouteTarget
  conversation_key?: string
  source?: string
  provider?: string
}

export interface RoutesConfig {
  version: number
  seeded_dialects?: string[]
  routes: RouteRule[]
}

/** dialects/ 目录下一个脚本此刻的状态（宿主回执） */
export interface AppliedDialect {
  id: string
  /** 引用它的规则 id（停用的也在内） */
  bound_routes: string[]
  loaded: boolean
  error: string | null
}

export interface RoutesApplied {
  version: number
  applied_at: number
  dialects: AppliedDialect[]
}

export interface RoutesResp {
  saved: RoutesConfig | null
  applied: RoutesApplied | null
}

/** 123 号：TLS MITM 免解密绕过配置（mitm-bypass.json）与自动熔断实时回执 */
export interface BypassRule {
  host: string
  process?: string
  port?: number
  enabled: boolean
  note?: string
}

export type BypassRuleSpec = string | BypassRule

export interface MitmBypassConfig {
  version: number
  auto_bypass: boolean
  rules: BypassRuleSpec[]
}

export interface AutoTrippedSnapshot {
  process: string
  host: string
  ch_fp: string
  state: 'open' | 'half_open'
  reason: string
  trips: number
  bypassed_flows: number
  expires_at_ms: number
}

export interface MitmBypassApplied {
  version: number
  applied_at: number
  auto_bypass: boolean
  rules: BypassRuleSpec[]
  auto_tripped: AutoTrippedSnapshot[]
}

export interface MitmBypassResp {
  saved: MitmBypassConfig | null
  applied: MitmBypassApplied | null
}

/** 125 号：方言插件列表项（合并 manifest + routes + 宿主装载回执） */
export interface DialectPluginItem {
  id: string
  name: string
  version: string | null
  author: string | null
  description: string | null
  has_manifest: boolean
  has_script: boolean
  default_route: Record<string, unknown> | null
  enabled: boolean
  loaded: boolean
  error: string | null
  routes: RouteRule[]
}

export interface DialectsResp {
  dialects_dir: string
  routes_version: number
  applied_version: number | null
  dialects: DialectPluginItem[]
}

export interface DialectSourceResp {
  id: string
  source: string
  manifest: Record<string, unknown> | null
}

/** 126 号：本地根证书信任与 Node/Electron 会话环境（NODE_EXTRA_CA_CERTS）快照 */
export interface CaTrustResp {
  platform: string
  ca_pem: string
  fingerprint: string
  system_trusted: boolean
  inject_node_ca: boolean
  launchctl_value: string | null
  node_env_active: boolean
  custom_conflict: string | null
  shell_export: string
}

/** 145 号 L2：单轮新增块计数摘要（零磁盘 IO） */
export interface DeltaCounts {
  sy: number
  tl: number
  ur: number
  tc: number
  tr: number
  th: number
  rw: number
}

/** 145 号 L2 + 146 号 L3 + 150 号无进程因果锚点：批量会话拓扑节点 */
export interface TopologyNode extends CallRow {
  cache_read_in_input: boolean
  prev_row_id: number | null
  prev_via: 'chain_id' | 'chain_m1' | 'prefix' | 'session_ref' | 'first_ur_id' | string | null
  has_prev_id: boolean
  session_ref: string | null
  response_ref: string | null
  first_sy_id: string | null
  has_user_turn: boolean
  user_preview?: string | null
  tool_preview?: string | null
  delta_counts: DeltaCounts
  causal_parent_id?: number | null
  causal_kind?: 'compact' | 'spawn' | 'return' | string | null
}

export interface ProcessFacet {
  process_name: string
  calls: number
  min_id: number
  max_id: number
  last_ts_ms: number
}

export interface AnalyticsFacets {
  min_id: number
  max_id: number
  total_calls: number
  processes: ProcessFacet[]
}

export interface TypeByteStat {
  type_prefix: string
  bytes: number
  count: number
}

export interface HeavyBlob {
  content_id: string
  type_prefix: string
  bytes: number
  introduced_at_call_id: number
  preview: string
}

export interface SliceAnatomy {
  call_count: number
  total_delta_bytes: number
  total_delta_blocks: number
  inherited_prefix_bytes: number
  inherited_prefix_blocks: number
  response_blobs_bytes: number
  by_type: TypeByteStat[]
  top_heavy_blobs: HeavyBlob[]
}

export interface CacheDiff {
  call_id: number
  parent_call_id: number | null
  parent_via: string | null
  reason: 'prefix_mutated' | 'ttl_expired' | 'model_switched' | 'cache_miss_unmutated' | 'no_parent' | string
  first_diff_index: number | null
  shared_prefix_blocks: number
  parent_block_count: number
  current_block_count: number
  block_type: string | null
  before_id: string | null
  after_id: string | null
  before_preview: string | null
  after_preview: string | null
  before_model: string | null
  after_model: string
  gap_ms: number | null
}

/** 双轮全量上下文与响应对比：单个有序块摘要 */
export interface SequenceBlock {
  index: number
  content_id: string
  block_type: string
  source: 'request' | 'response' | string
  bytes: number
  label: string
  preview: string
}

export interface CallSequence {
  id: number
  model: string
  request_blocks: SequenceBlock[]
  response_blocks: SequenceBlock[]
}

/** 147 号：会话置顶（Pin）与手动名称 / 标签持久化结构 */
export interface SessionAnnotation {
  pinned?: boolean
  label?: string
  tags?: string[]
  anchor_ids?: number[]
  session_ref?: string | null
  updated_at?: number
}

export interface SessionAnnotationsStore {
  title_mode?: 'last' | 'first'
  hide_single_turn?: boolean
  sessions: Record<string, SessionAnnotation>
}
