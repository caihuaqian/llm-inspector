import { Alert, Drawer, Empty, Spin, Tabs, Tag } from 'antd'
import { ClockCircleOutlined, CodeOutlined, GlobalOutlined } from '@ant-design/icons'
import type { CallContent, CallDetail } from './types'
import { JsonView } from './JsonView'
import { CallContentView } from './CallContentView'
import { ProviderBadge } from './CallTable'
import { durationLabel, fmtTokens, processLabel, providerInfo, timeLabel, transportInfo } from './display'

export function CallDetailDrawer({ open, detail, loading, error, content, response, onOpenCall, onClose }: {
  open: boolean; detail: CallDetail | null; loading: boolean; error: string;
  content: CallContent | null; response: string
  onOpenCall: (id: number) => void; onClose: () => void
}) {
  // 47 号：默认「内容」页签；「请求」= request_head_json（v6 LisHead 小参数）
  const contentTab = detail
    ? { key: 'content', label: '内容', children: <CallContentView detail={detail} content={content} onOpenCall={onOpenCall} /> }
    : null
  const jsonTab = (key: string, label: string, text: string, emptyNote: string) => text
    ? { key, label, children: <JsonView key={`${detail?.id}-${key}`} text={text} name={label} /> }
    : { key, label, children: <Empty description={emptyNote} image={Empty.PRESENTED_IMAGE_SIMPLE} /> }

  return <Drawer className="call-drawer" title={<span className="drawer-heading">调用详情<span>#{detail?.id ?? '…'}</span></span>}
    size="min(820px, 94vw)" open={open} onClose={onClose}>
    {error ? <Alert type="error" title={error} showIcon /> : loading || !detail ? <div className="center" aria-label="正在读取调用详情"><Spin /></div> : <>
      <div className="detail-heading"><ProviderBadge provider={detail.provider} />{(() => {
        // 100 号：WS / SSE / HTTP——同一个接口两种传输入口时一眼分得开
        const transport = transportInfo(detail)
        return transport && <Tag color={transport.color} style={{ marginInlineStart: 8 }}>传输 {transport.label}</Tag>
      })()}<span className="secondary">{providerInfo(detail.provider).protocol}</span></div>
      <h2 className="detail-model">{detail.model || '未识别模型'}</h2>
      <div className="detail-meta">
        <span><CodeOutlined />{processLabel(detail.process_name)}{detail.pid ? ` · ${detail.pid}` : ''}</span>
        <span><ClockCircleOutlined />{timeLabel(detail.ts_ms)} · {durationLabel(detail.duration_ms)}</span>
        {detail.destination && <span className="detail-destination"><GlobalOutlined />{detail.destination}</span>}
        <span className="mono" title="定位键：sqlite calls.id（对 Claude 报这条即可）">id={detail.id}{detail.flow_id ? ` · flow=${detail.flow_id}` : ''}</span>
        {detail.session_ref && <span className="mono" title="会话标识：这条记录属于哪个对话（同一会话的各轮据此串成链）">session={detail.session_ref}</span>}
        {detail.response_ref && <span className="mono" title="响应标识：下一轮带上它就接在这条记录后面">resp={detail.response_ref}</span>}
      </div>
      <div className="detail-stats">
        {[
          ['输入 tokens', detail.input_tokens], ['输出 tokens', detail.output_tokens],
          ['缓存读取', detail.cache_read], ['缓存写入', detail.cache_write],
        ].map(([title, value]) => <div key={title}><span>{title}</span><strong className="mono">{fmtTokens(Number(value))}</strong></div>)}
      </div>
      {detail.parser_errors > 0 && <Alert className="detail-alert" type="warning" showIcon title={`此调用有 ${detail.parser_errors} 个解析错误，原始数据仍可查看。`} />}
      {detail.content_preview && <section className="preview"><h3>响应预览</h3><div className="preview-text">{detail.content_preview}</div></section>}
      <Tabs className="detail-tabs" items={[
        ...(contentTab ? [contentTab] : []),
        jsonTab('head', '请求', detail.request_head_json ?? '', '未保存请求头（LisHead）'),
        jsonTab('resp', '响应', response, '未保存响应体'),
      ]} />
    </>}
  </Drawer>
}
