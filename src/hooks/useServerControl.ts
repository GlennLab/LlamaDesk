// React hook over the typed Tauri API for server control. Returns an object.
import { useCallback, useEffect, useRef, useState } from 'react'
import {
  describeError,
  getServerOutput,
  getServerStatus,
  restartServer,
  startServer,
  stopServer,
} from '../lib/api'
import type { ServerProcessStatus } from '../types'

/** Poll interval for status and output while the page is visible. */
export const SERVER_POLL_INTERVAL_MS = 4000

/** State returned by {@link useServerControl}. */
export interface ServerControlState {
  status: ServerProcessStatus | null
  /** Output lines, oldest-first. */
  output: string[]
  loading: boolean
  /** True while a start/stop/restart operation is in flight. */
  busy: boolean
  error: string | null
  start: () => Promise<void>
  stop: () => Promise<void>
  restart: () => Promise<void>
}

/**
 * Loads the managed server status and output on mount, polls both every
 * {@link SERVER_POLL_INTERVAL_MS} while the page is visible, and exposes
 * start/stop/restart actions guarded against re-entry. A poll error never
 * clears the last good status.
 */
export function useServerControl(): ServerControlState {
  const [status, setStatus] = useState<ServerProcessStatus | null>(null)
  const [output, setOutput] = useState<string[]>([])
  const [loading, setLoading] = useState(true)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const mounted = useRef(true)
  const busyRef = useRef(false)

  const refresh = useCallback(async (): Promise<void> => {
    try {
      const [nextStatus, nextOutput] = await Promise.all([
        getServerStatus(),
        getServerOutput(),
      ])
      if (!mounted.current) return
      setStatus(nextStatus)
      setOutput(nextOutput.lines)
      setError(null)
    } catch (e) {
      if (mounted.current) setError(describeError(e))
    } finally {
      if (mounted.current) setLoading(false)
    }
  }, [])

  useEffect(() => {
    mounted.current = true
    void refresh()

    // Skip ticks while the tab is hidden; the next visible tick refetches.
    const timer = setInterval(() => {
      if (document.visibilityState !== 'hidden') void refresh()
    }, SERVER_POLL_INTERVAL_MS)

    return () => {
      mounted.current = false
      clearInterval(timer)
    }
  }, [refresh])

  /** Runs one control action; re-entry while busy is ignored. */
  const runAction = useCallback(
    (action: () => Promise<unknown>): Promise<void> => {
      if (busyRef.current) return Promise.resolve()
      busyRef.current = true
      setBusy(true)
      setError(null)
      return action()
        .then(() => refresh())
        .catch((e) => {
          if (mounted.current) setError(describeError(e))
        })
        .finally(() => {
          busyRef.current = false
          if (mounted.current) setBusy(false)
        })
    },
    [refresh],
  )

  const start = useCallback((): Promise<void> => runAction(() => startServer()), [runAction])
  const stop = useCallback((): Promise<void> => runAction(() => stopServer()), [runAction])
  const restart = useCallback((): Promise<void> => runAction(() => restartServer()), [runAction])

  return { status, output, loading, busy, error, start, stop, restart }
}