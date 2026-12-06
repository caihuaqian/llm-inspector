import { Alert, Drawer, Empty, Spin, Tabs } from 'antd'
import { ClockCircleOutlined, CodeOutlined, GlobalOutlined } from '@ant-design/icons'
import type { CallDetail } from './types'
import { JsonView } from './JsonView'
import { CallContentView } from './CallContentView'
import { ProviderBadge } from './CallTable'
import { durationLabel, fmtTokens, processLabel, providerInfo, timeLabel } from './display'

export function CallDetailDrawer({ open, detail, loading, error, request, response, onClose }: {
  open: boolean; detail: CallDetail | null; loading: boolean; error: string;
  request: string; response: string; onClose: () => void
}) {
  // 47 号：默认「内容」页签——先读内容、再看 JSON；用法量沿用抽屉上方现有口径
  const contentTab = detail
    ? { key: 'content', label: '内容', children: <CallContentView detail={detail} request={request} response={response} /> }
    : null
  const body = (text: string, name: string) => text
    ? <JsonView key={`${detail?.id}-${name}`} text={text} name={name} />
    : <Empty description={`未保存${name === 'Request' ? '请求' : '响应'}体`} image={Empty.PRESENTED_IMAGE_SIMPLE} />

  return <Drawer className="call-drawer" title={<span className="drawer-heading">调用详情<span>#{detail?.id ?? '…'}</span></span>}
    size="min(820px, 94vw)" open={open} onClose={onClose}>
    {error ? <Alert type="error" title={error} showIcon /> : loading || !detail ? <div className="center" aria-label="正在读取调用详情"><Spin /></div> : <>
      <div className="detail-heading"><ProviderBadge provider={detail.provider} /><span className="secondary">{providerInfo(detail.provider).protocol}</span></div>
      <h2 className="detail-model">{detail.model || '未识别模型'}</h2>
      <div className="detail-meta">
        <span><CodeOutlined />{processLabel(detail.process_name)}{detail.pid ? ` · ${detail.pid}` : ''}</span>
        <span><ClockCircleOutlined />{timeLabel(detail.ts_ms)} · {durationLabel(detail.duration_ms)}</span>
        {detail.destination && <span className="detail-destination"><GlobalOutlined />{detail.destination}</span>}
        <span className="mono" title="定位键：sqlite calls.id（对 Claude 报这条即可）">id={detail.id}{detail.flow_id ? ` · flow=${detail.flow_id}` : ''}</span>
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
        { key: 'req', label: '请求 · Request', children: body(request, 'Request') },
        { key: 'resp', label: '响应 · Response', children: body(response, 'Response') },
      ]} />
    </>}
  </Drawer>
}
