// Servers — manage the llama.cpp server script: status, start/stop/restart,
// script path and recent output. Output is rendered as plain text only.
import { useEffect, useState } from 'react'
import { ConnectionBadge } from '../components/layout'
import { Badge, EmptyState, ErrorBanner, Loading, MetricRow, Panel } from '../components/ui'
import type { Tone } from '../components/ui'
import { useServerControl } from '../hooks/useServerControl'
import { useSettings, useSnapshotContext } from '../hooks/useMonitor'
import { PLACEHOLDER } from '../types'
import type { ServerProcessState } from '../types'

/** Badge tone per managed process state. */
const STATE_TONES: Record<ServerProcessState, Tone> = {
  stopped: 'default',
  starting: 'accent',
  running: 'ok',
  stopping: 'warn',
}

/** Start is only allowed from the stopped state. */
function canStart(state: ServerProcessState | null | undefined): boolean {
  return state === 'stopped'
}

/** Stop and Restart are only allowed while the group is up. */
function canSignal(state: ServerProcessState | null | undefined): boolean {
  return state === 'running' || state === 'starting'
}

function Servers() {
  const { status, output, loading, busy, error, start, stop, restart } = useServerControl()
  // Server health comes from the shared monitor snapshot — never poll twice.
  const { snapshot } = useSnapshotContext()
  const { config, saving, error: settingsError, save } = useSettings()
  const [scriptInput, setScriptInput] = useState<string | null>(null)
  const [pathDirty, setPathDirty] = useState(false)
  const [pathError, setPathError] = useState<string | null>(null)
  const [pathNotice, setPathNotice] = useState<{ tone: Tone; message: string } | null>(null)

  useEffect(() => {
    if (config !== null && !pathDirty) setScriptInput(config.scriptPath)
  }, [config, pathDirty])

  async function onSavePath() {
    if (config === null) return
    const trimmed = (scriptInput ?? '').trim()
    if (trimmed === '') {
      setPathError('Required')
      return
    }
    setPathError(null)
    setPathNotice(null)
    try {
      // Persist through the existing settings flow; the backend validates.
      await save({ ...config, scriptPath: trimmed })
      setPathDirty(false)
      setPathNotice({ tone: 'ok', message: 'Script path saved.' })
    } catch {
      // Failure is already surfaced by the settings error banner above.
    }
  }

  return (
    <div className="stack">
      {error ? <ErrorBanner message={error} /> : null}
      {settingsError ? <ErrorBanner message={settingsError} /> : null}

      <Panel title="Server process" subtitle="The script LlamaDesk manages">
        {status === null && loading ? (
          <Loading label="Loading server status…" />
        ) : status === null ? (
          <EmptyState
            title="No status"
            message="The server status could not be loaded."
          />
        ) : (
          <div className="stack">
            <MetricRow
              label="State"
              value={
                <Badge tone={STATE_TONES[status.state]}>
                  {status.state.charAt(0).toUpperCase() + status.state.slice(1)}
                </Badge>
              }
            />
            <MetricRow label="PID" value={status.pid ?? PLACEHOLDER} />
            <MetricRow label="Script" value={status.scriptPath} />
            <MetricRow
              label="Health"
              value={<ConnectionBadge state={snapshot?.connection ?? 'disconnected'} />}
            />
            <div className="row" style={{ gap: 8, flexWrap: 'wrap' }}>
              <button
                type="button"
                className="btn btn-primary"
                disabled={busy || !canStart(status.state)}
                onClick={() => void start()}
              >
                Start
              </button>
              <button
                type="button"
                className="btn"
                disabled={busy || !canSignal(status.state)}
                onClick={() => void stop()}
              >
                Stop
              </button>
              <button
                type="button"
                className="btn"
                disabled={busy || !canSignal(status.state)}
                onClick={() => void restart()}
              >
                Restart
              </button>
            </div>
          </div>
        )}
      </Panel>

      <Panel title="Script path" subtitle="Persisted via settings; validated by the backend">
        <div className="stack">
          <div>
            <label htmlFor="script-path">Script path</label>
            <input
              id="script-path"
              type="text"
              value={scriptInput ?? ''}
              onChange={(e) => {
                setScriptInput(e.target.value)
                setPathDirty(true)
              }}
              spellCheck={false}
            />
            {pathError ? (
              <div className="error-message" style={{ color: 'var(--danger)', fontSize: 12, marginTop: 4 }}>
                {pathError}
              </div>
            ) : null}
          </div>
          <div className="row" style={{ gap: 8 }}>
            <button
              type="button"
              className="btn btn-primary"
              disabled={saving}
              onClick={() => void onSavePath()}
            >
              {saving ? 'Saving…' : 'Save path'}
            </button>
          </div>
          {pathNotice ? (
            pathNotice.tone === 'danger' ? (
              <ErrorBanner message={pathNotice.message} />
            ) : (
              <Badge tone="ok">{pathNotice.message}</Badge>
            )
          ) : null}
        </div>
      </Panel>

      <Panel title="Server output" subtitle="Most recent lines, oldest first">
        {output.length > 0 ? (
          <pre style={{ margin: 0, maxHeight: 320, overflowY: 'auto' }}>{output.join('\n')}</pre>
        ) : (
          <EmptyState
            title="No output yet"
            message="Start the server to see its output here."
          />
        )}
      </Panel>
    </div>
  )
}

export default Servers