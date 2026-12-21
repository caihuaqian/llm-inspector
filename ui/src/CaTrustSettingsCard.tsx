import { useCallback, useEffect, useState } from 'react'
import { Alert, Button, Popconfirm, Switch, Tag, Tooltip } from 'antd'
import { CheckOutlined, CopyOutlined, SafetyCertificateOutlined } from '@ant-design/icons'
import { useTranslation } from 'react-i18next'
import { fetchCaTrust, setNodeCaEnv, setSystemCaTrust } from './api'
import type { CaTrustResp } from './types'

/**
 * 126 号：本地根证书与 Node/Electron 运行时信任卡片（#settings 顶部）。
 * 1. 显式管理 macOS 登录钥匙串中的本地根证书信任（绝不后台静默修改）；
 * 2. 显式开关 macOS 桌面会话的 NODE_EXTRA_CA_CERTS（解决 WorkBuddy / Cursor / VS Code 等
 *    内置 Node 运行时跳过系统钥匙串导致的周边接口报错与自动熔断误伤），开启后跨重启自动维持。
 */
export function CaTrustSettingsCard() {
  const { t } = useTranslation()
  const [state, setState] = useState<CaTrustResp | null>(null)
  const [busySys, setBusySys] = useState(false)
  const [busyNode, setBusyNode] = useState(false)
  const [copied, setCopied] = useState(false)
  const [msg, setMsg] = useState<{ kind: 'ok' | 'err' | 'info'; text: string } | null>(null)

  const load = useCallback(async () => {
    try {
      setState(await fetchCaTrust())
    } catch {
      // 主设置页已统一报连接状态
    }
  }, [])

  useEffect(() => { void load() }, [load])

  const onSystemTrust = async (trusted: boolean) => {
    setBusySys(true)
    setMsg(null)
    const res = await setSystemCaTrust(trusted)
    setBusySys(false)
    if (!res.ok) {
      setMsg({ kind: 'err', text: res.error ?? t('caTrust.opFailed') })
      return
    }
    if (res.data) setState(res.data)
    setMsg({
      kind: 'ok',
      text: trusted ? t('caTrust.trustedMsg') : t('caTrust.untrustedMsg'),
    })
  }

  const onToggleNodeEnv = async (enabled: boolean) => {
    setBusyNode(true)
    setMsg(null)
    const res = await setNodeCaEnv(enabled)
    setBusyNode(false)
    if (!res.ok) {
      setMsg({ kind: 'err', text: res.error ?? t('caTrust.setFailed') })
      return
    }
    if (res.data) setState(res.data)
    setMsg(enabled
      ? { kind: 'info', text: t('caTrust.nodeEnabledMsg') }
      : { kind: 'ok', text: t('caTrust.nodeDisabledMsg') })
  }

  const onCopyExport = async () => {
    if (!state?.shell_export) return
    try {
      await navigator.clipboard.writeText(state.shell_export)
      setCopied(true)
      window.setTimeout(() => setCopied(false), 1800)
    } catch {
      // 忽略剪贴板权限异常
    }
  }

  if (!state) return null
  const canManage = state.platform === 'macos' || state.platform === 'windows'
  const isWin = state.platform === 'windows'
  const shortFp = state.fingerprint ? `${state.fingerprint.slice(0, 16)}…` : ''

  return (
    <section className="cc-section">
      <header className="cc-section-head">
        <span className="cc-section-toggle"><SafetyCertificateOutlined /> {t('caTrust.title')}</span>
        <span className="cc-meta">{t('caTrust.meta')}</span>
      </header>
      <div className="settings-body">
        {msg && (
          <Alert
            className="drill-banner"
            type={msg.kind === 'ok' ? 'success' : msg.kind === 'err' ? 'error' : 'info'}
            showIcon
            title={msg.text}
          />
        )}

        <div className="rule-list">
          <div className="rule-row" style={{ flexWrap: 'wrap', rowGap: 6 }}>
            {canManage ? (
              state.system_trusted ? (
                <Popconfirm
                  title={t('caTrust.removeConfirmTitle')}
                  description={t('caTrust.removeConfirmDesc')}
                  onConfirm={() => void onSystemTrust(false)}
                >
                  <Switch size="small" checked loading={busySys} />
                </Popconfirm>
              ) : (
                <Switch
                  size="small"
                  checked={false}
                  loading={busySys}
                  onChange={(v) => { if (v) void onSystemTrust(true) }}
                />
              )
            ) : (
              <Switch size="small" checked={false} disabled />
            )}
            <strong>{t(isWin ? 'caTrust.systemRowTitleWin' : 'caTrust.systemRowTitle')}</strong>
            {canManage ? (
              state.system_trusted
                ? <Tag variant="filled" color="green">{t('caTrust.statusTrusted')}</Tag>
                : <Tag variant="filled" color="gold">{t('caTrust.statusUntrusted')}</Tag>
            ) : (
              <Tag variant="filled">{t('caTrust.statusManual')}</Tag>
            )}
            <Tooltip title={t('caTrust.fpTip', { fp: state.fingerprint })}>
              <code className="cc-meta mono" style={{ flexBasis: '100%', paddingLeft: 38 }}>
                {state.ca_pem}{shortFp ? ` · ${shortFp}` : ''}
              </code>
            </Tooltip>
          </div>

          {canManage && (
            <div className="rule-row" style={{ flexWrap: 'wrap', rowGap: 6 }}>
              <Switch
                size="small"
                checked={state.inject_node_ca || state.node_env_active}
                loading={busyNode}
                disabled={Boolean(state.custom_conflict)}
                onChange={(v) => void onToggleNodeEnv(v)}
              />
              <strong>{t('caTrust.nodeRowTitlePrefix')}<code>NODE_EXTRA_CA_CERTS</code>{t('caTrust.nodeRowTitleSuffix')}</strong>
              {state.custom_conflict ? (
                <Tooltip title={t('caTrust.customConflictTip', { val: state.custom_conflict })}>
                  <Tag variant="filled" color="blue">{t('caTrust.statusExternal')}</Tag>
                </Tooltip>
              ) : state.node_env_active ? (
                <Tag variant="filled" color="green">{t('caTrust.statusActive')}</Tag>
              ) : (
                <Tag variant="filled">{t('caTrust.statusInactive')}</Tag>
              )}
              <span className="cc-meta" style={{ flexBasis: '100%', paddingLeft: 38 }}>
                {t('caTrust.nodeRowDesc')}
              </span>
            </div>
          )}
        </div>

        <div className="settings-row" style={{ flexWrap: 'wrap', gap: 8 }}>
          <span className="cc-meta">{t('caTrust.cliExportHintPrefix')}<code>{isWin ? '$PROFILE' : '~/.zshrc'}</code>{t('caTrust.cliExportHintSuffix')}</span>
          <code className="mono cc-meta" style={{ userSelect: 'all' }}>{state.shell_export}</code>
          <Button size="small" icon={copied ? <CheckOutlined /> : <CopyOutlined />} onClick={() => void onCopyExport()}>
            {copied ? t('common.copied') : t('common.copy')}
          </Button>
        </div>
      </div>
    </section>
  )
}
