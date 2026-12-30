import { Alert, Drawer, Empty, Spin, Tabs, Tag } from 'antd'
import { ClockCircleOutlined, CodeOutlined, GlobalOutlined } from '@ant-design/icons'
import { useTranslation } from 'react-i18next'
import type { CallContent, CallDetail } from './types'
import { JsonView } from './JsonView'
import { CallContentView } from './CallContentView'
import { ProviderBadge } from './CallTable'
import { durationLabel, fmtTokens, processLabel, providerInfo, timeLabel, transportInfo } from './display'
import { fmtBytes } from './analyticsEngine'

export function CallDetailDrawer({ open, detail, loading, error, content, response, onOpenCall, onClose }: {
  open: boolean; detail: CallDetail | null; loading: boolean; error: string;
  content: CallContent | null; response: string
  onOpenCall: (id: number) => void; onClose: () => void
}) {
  const { t } = useTranslation()
  // 47 号：默认「内容」页签；「请求」= request_head_json（v6 LisHead 小参数）
  const contentTab = detail
    ? { key: 'content', label: t('drawer.tabContent'), children: <CallContentView detail={detail} content={content} onOpenCall={onOpenCall} /> }
    : null
  const jsonTab = (key: string, label: string, text: string, emptyNote: string) => text
    ? { key, label, children: <JsonView key={`${detail?.id}-${key}`} text={text} name={label} /> }
    : { key, label, children: <Empty description={emptyNote} image={Empty.PRESENTED_IMAGE_SIMPLE} /> }

  return <Drawer className="call-drawer" title={<span className="drawer-heading">{t('drawer.title')}<span>#{detail?.id ?? '…'}</span></span>}
    size="min(820px, 94vw)" open={open} onClose={onClose}>
    {error ? <Alert type="error" title={error} showIcon /> : loading || !detail ? <div className="center" aria-label={t('drawer.loadingAria')}><Spin /></div> : <>
      <div className="detail-heading"><ProviderBadge provider={detail.provider} />{(() => {
        // 100 号：WS / SSE / HTTP——同一个接口两种传输入口时一眼分得开
        const transport = transportInfo(detail)
        return transport && <Tag color={transport.color} style={{ marginInlineStart: 8 }}>{t('drawer.transport', { label: transport.label })}</Tag>
      })()}<span className="secondary">{providerInfo(detail.provider).protocol}</span></div>
      <h2 className="detail-model">{detail.model || t('common.unidentifiedModel')}</h2>
      <div className="detail-meta">
        <span><CodeOutlined />{processLabel(detail.process_name)}{detail.pid ? ` · ${detail.pid}` : ''}</span>
        <span><ClockCircleOutlined />{timeLabel(detail.ts_ms)} · {durationLabel(detail.duration_ms)}</span>
        {detail.destination && <span className="detail-destination"><GlobalOutlined />{detail.destination}</span>}
        <span className="mono" title={t('drawer.idTitle')}>id={detail.id}{detail.flow_id ? ` · flow=${detail.flow_id}` : ''}</span>
        {detail.session_ref && <span className="mono" title={t('drawer.sessionTitle')}>session={detail.session_ref}</span>}
        {detail.response_ref && <span className="mono" title={t('drawer.respTitle')}>resp={detail.response_ref}</span>}
      </div>
      <div className="detail-stats">
        {[
          [t('drawer.statInput'), detail.input_tokens], [t('drawer.statOutput'), detail.output_tokens],
          [t('drawer.statCacheRead'), detail.cache_read], [t('drawer.statCacheWrite'), detail.cache_write],
        ].map(([title, value]) => <div key={title}><span>{title}</span><strong className="mono">{fmtTokens(Number(value))}</strong></div>)}
      </div>
      {(detail.ttft_ms != null || detail.conn_reused != null || detail.abort_source || detail.wire_req_bytes != null) && (
        <div className="detail-l3-strip mono">
          {detail.ttft_ms != null && (
            <Tag color="blue">{t('drawer.l3Ttft')}: {durationLabel(detail.ttft_ms)}</Tag>
          )}
          {detail.ttft_ms != null && detail.first_output_ms != null && detail.first_output_ms > detail.ttft_ms && (
            <Tag color="purple">{t('drawer.l3Thinking')}: {durationLabel(detail.first_output_ms - detail.ttft_ms)}</Tag>
          )}
          {detail.first_output_ms != null && detail.duration_ms > detail.first_output_ms && (
            <Tag color="cyan">
              {t('drawer.l3OutputStream')}: {durationLabel(detail.duration_ms - detail.first_output_ms)}
              {detail.output_tokens > 0 && detail.duration_ms - detail.first_output_ms > 20
                ? ` (${(detail.output_tokens / ((detail.duration_ms - detail.first_output_ms) / 1000)).toFixed(1)} tok/s)`
                : ''}
            </Tag>
          )}
          {detail.conn_reused != null && (
            <Tag color={detail.conn_reused ? 'green' : 'default'}>
              {detail.conn_reused ? t('drawer.l3ConnReused') : t('drawer.l3ConnNew', { ms: detail.connect_ms ?? 0 })}
            </Tag>
          )}
          {detail.abort_source && (
            <Tag color="warning">
              {detail.abort_source === 'client_abort'
                ? t('drawer.l3AbortClient')
                : detail.abort_source === 'upstream_error'
                  ? t('drawer.l3AbortUpstream')
                  : detail.abort_source === 'timeout'
                    ? t('drawer.l3AbortTimeout')
                    : detail.abort_source}
            </Tag>
          )}
          {(detail.wire_req_bytes != null || detail.wire_resp_bytes != null) && (
            <Tag>
              {t('drawer.l3Wire', {
                req: fmtBytes(detail.wire_req_bytes ?? 0),
                resp: fmtBytes(detail.wire_resp_bytes ?? 0),
              })}
            </Tag>
          )}
        </div>
      )}
      {detail.parser_errors > 0 && <Alert className="detail-alert" type="warning" showIcon title={t('drawer.parseAlert', { count: detail.parser_errors })} />}
      {detail.content_preview && <section className="preview"><h3>{t('drawer.responsePreview')}</h3><div className="preview-text">{detail.content_preview}</div></section>}
      <Tabs className="detail-tabs" items={[
        ...(contentTab ? [contentTab] : []),
        jsonTab('head', t('drawer.tabRequest'), detail.request_head_json ?? '', t('drawer.emptyRequest')),
        jsonTab('resp', t('drawer.tabResponse'), response, t('drawer.emptyResponse')),
      ]} />
    </>}
  </Drawer>
}
