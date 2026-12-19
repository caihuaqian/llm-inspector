import { useCallback, useEffect, useState } from 'react'
import { Alert, Button, Popconfirm, Switch, Tag, Tooltip } from 'antd'
import { CheckOutlined, CopyOutlined, SafetyCertificateOutlined } from '@ant-design/icons'
import { fetchCaTrust, setNodeCaEnv, setSystemCaTrust } from './api'
import type { CaTrustResp } from './types'

/**
 * 126 号：本地根证书与 Node/Electron 运行时信任卡片（#settings 顶部）。
 * 1. 显式管理 macOS 登录钥匙串中的本地根证书信任（绝不后台静默修改）；
 * 2. 显式开关 macOS 桌面会话的 NODE_EXTRA_CA_CERTS（解决 WorkBuddy / Cursor / VS Code 等
 *    内置 Node 运行时跳过系统钥匙串导致的周边接口报错与自动熔断误伤），开启后跨重启自动维持。
 */
export function CaTrustSettingsCard() {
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
      setMsg({ kind: 'err', text: res.error ?? '操作失败' })
      return
    }
    if (res.data) setState(res.data)
    setMsg({
      kind: 'ok',
      text: trusted
        ? '已写入登录钥匙串信任；建议同时开启下方 Node/Electron 桌面应用兼容开关。'
        : '已移除本地根证书信任，并同步清理了桌面会话 NODE_EXTRA_CA_CERTS。',
    })
  }

  const onToggleNodeEnv = async (enabled: boolean) => {
    setBusyNode(true)
    setMsg(null)
    const res = await setNodeCaEnv(enabled)
    setBusyNode(false)
    if (!res.ok) {
      setMsg({ kind: 'err', text: res.error ?? '设置失败' })
      return
    }
    if (res.data) setState(res.data)
    setMsg(enabled
      ? { kind: 'info', text: '已为桌面会话注入 NODE_EXTRA_CA_CERTS（每次启动 LIS 会自动维持）。若目标应用（如 WorkBuddy / Cursor）当前已打开，请退出（⌘Q）并从 Dock 重新打开一次即可生效。' }
      : { kind: 'ok', text: '已关闭并清理桌面会话 NODE_EXTRA_CA_CERTS（已打开的应用重启后恢复默认）。' })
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
  const isMac = state.platform === 'macos'
  const shortFp = state.fingerprint ? `${state.fingerprint.slice(0, 16)}…` : ''

  return (
    <section className="cc-section">
      <header className="cc-section-head">
        <span className="cc-section-toggle"><SafetyCertificateOutlined /> 根证书与运行时信任</span>
        <span className="cc-meta">HTTPS 明文观测前置条件；仅在您显式操作时变更本机信任设置</span>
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
            {isMac ? (
              state.system_trusted ? (
                <Popconfirm
                  title="移除本地根证书信任？"
                  description="移除后浏览器与桌面应用的 HTTPS 流量将无法解密观测。"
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
            <strong>系统根证书（登录钥匙串）</strong>
            {isMac ? (
              state.system_trusted
                ? <Tag variant="filled" color="green">已信任</Tag>
                : <Tag variant="filled" color="gold">未信任</Tag>
            ) : (
              <Tag variant="filled">手动信任</Tag>
            )}
            <Tooltip title={`指纹 SHA-256: ${state.fingerprint}`}>
              <code className="cc-meta mono" style={{ flexBasis: '100%', paddingLeft: 38 }}>
                {state.ca_pem}{shortFp ? ` · ${shortFp}` : ''}
              </code>
            </Tooltip>
          </div>

          {isMac && (
            <div className="rule-row" style={{ flexWrap: 'wrap', rowGap: 6 }}>
              <Switch
                size="small"
                checked={state.inject_node_ca || state.node_env_active}
                loading={busyNode}
                disabled={Boolean(state.custom_conflict)}
                onChange={(v) => void onToggleNodeEnv(v)}
              />
              <strong>Node / Electron 桌面应用兼容（<code>NODE_EXTRA_CA_CERTS</code>）</strong>
              {state.custom_conflict ? (
                <Tooltip title={`当前环境已由外部设为：${state.custom_conflict}`}>
                  <Tag variant="filled" color="blue">外部自定义</Tag>
                </Tooltip>
              ) : state.node_env_active ? (
                <Tag variant="filled" color="green">已生效</Tag>
              ) : (
                <Tag variant="filled">未开启</Tag>
              )}
              <span className="cc-meta" style={{ flexBasis: '100%', paddingLeft: 38 }}>
                让 WorkBuddy、Cursor、VS Code 等内置 Node 运行时的桌面应用信任本地根证书，避免其跳过系统钥匙串导致积分/同步接口报错或触发自动熔断（新安装或首次开启后重开一次目标应用生效）。
              </span>
            </div>
          )}
        </div>

        <div className="settings-row" style={{ flexWrap: 'wrap', gap: 8 }}>
          <span className="cc-meta">终端 CLI 工具可选配置（按需写入 <code>~/.zshrc</code>）：</span>
          <code className="mono cc-meta" style={{ userSelect: 'all' }}>{state.shell_export}</code>
          <Button size="small" icon={copied ? <CheckOutlined /> : <CopyOutlined />} onClick={() => void onCopyExport()}>
            {copied ? '已复制' : '复制'}
          </Button>
        </div>
      </div>
    </section>
  )
}
