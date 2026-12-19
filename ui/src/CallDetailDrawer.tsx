import { Alert, Drawer, Empty, Spin, Tabs, Tag } from 'antd'
import { ClockCircleOutlined, CodeOutlined, GlobalOutlined } from '@ant-design/icons'
import { useTranslation } from 'react-i18next'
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
