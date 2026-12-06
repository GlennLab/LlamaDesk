import { act, renderHook } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { SERVER_POLL_INTERVAL_MS, useServerControl } from './useServerControl'

// Hoisted so the vi.mock factory can reference the spies.
const api = vi.hoisted(() => ({
  getServerStatus: vi.fn(),
  getServerOutput: vi.fn(),
  startServer: vi.fn(),
  stopServer: vi.fn(),
  restartServer: vi.fn(),
}))

// Keep the real describeError so error strings exercise the production path.
vi.mock('../lib/api', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../lib/api')>()
  return {
    ...actual,
    getServerStatus: api.getServerStatus,
    getServerOutput: api.getServerOutput,
    startServer: api.startServer,
    stopServer: api.stopServer,
    restartServer: api.restartServer,
  }
})

/** Flushes pending microtasks so promise-based hook state settles. */
async function flush(): Promise<void> {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(0)
  })
}

describe('useServerControl', () => {
  beforeEach(() => {
    vi.useFakeTimers()
    api.getServerStatus.mockResolvedValue({
      state: 'stopped',
      pid: null,
      scriptPath: '~/llama.cpp/run-llama-models.sh',
    })
    api.getServerOutput.mockResolvedValue({ lines: ['ready'] })
    api.startServer.mockResolvedValue(undefined)
    api.stopServer.mockResolvedValue(undefined)
    api.restartServer.mockResolvedValue(undefined)
  })

  afterEach(() => {
    vi.useRealTimers()
    // Restores spies (e.g. the document.visibilityState stub) between tests.
    vi.restoreAllMocks()
  })

  it('should load status and output on mount', async () => {
    // Arrange & Act
    const { result } = renderHook(() => useServerControl())
    await flush()

    // Assert
    expect(api.getServerStatus).toHaveBeenCalledTimes(1)
    expect(api.getServerOutput).toHaveBeenCalledTimes(1)
    expect(result.current.status?.state).toBe('stopped')
    expect(result.current.output).toEqual(['ready'])
    expect(result.current.loading).toBe(false)
    expect(result.current.error).toBeNull()
  })

  it('should poll status and output every 4 seconds', async () => {
    // Arrange
    const { result } = renderHook(() => useServerControl())
    await flush()

    // Act
    await act(async () => {
      await vi.advanceTimersByTimeAsync(SERVER_POLL_INTERVAL_MS)
    })

    // Assert
    expect(SERVER_POLL_INTERVAL_MS).toBe(4000)
    expect(api.getServerStatus).toHaveBeenCalledTimes(2)
    expect(api.getServerOutput).toHaveBeenCalledTimes(2)
    expect(result.current.loading).toBe(false)
  })

  it('should skip polling ticks while the page is hidden', async () => {
    // Arrange
    vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('hidden')
    renderHook(() => useServerControl())
    await flush()

    // Act
    await act(async () => {
      await vi.advanceTimersByTimeAsync(SERVER_POLL_INTERVAL_MS)
    })

    // Assert
    expect(api.getServerStatus).toHaveBeenCalledTimes(1)
  })

  it('should keep the last good status when a poll fails', async () => {
    // Arrange
    const { result } = renderHook(() => useServerControl())
    await flush()
    api.getServerStatus.mockRejectedValue('ipc closed')

    // Act
    await act(async () => {
      await vi.advanceTimersByTimeAsync(SERVER_POLL_INTERVAL_MS)
    })

    // Assert
    expect(result.current.status?.state).toBe('stopped')
    expect(result.current.error).toBe('ipc closed')
  })

  it('should invoke server_start, refresh, and clear busy when start succeeds', async () => {
    // Arrange
    const { result } = renderHook(() => useServerControl())
    await flush()

    // Act
    await act(async () => {
      await result.current.start()
    })

    // Assert
    expect(api.startServer).toHaveBeenCalledTimes(1)
    // The action refreshed status and output once more.
    expect(api.getServerStatus).toHaveBeenCalledTimes(2)
    expect(result.current.busy).toBe(false)
    expect(result.current.error).toBeNull()
  })

  it('should invoke server_stop and server_restart through their own commands', async () => {
    // Arrange
    const { result } = renderHook(() => useServerControl())
    await flush()

    // Act
    await act(async () => {
      await result.current.stop()
    })
    await act(async () => {
      await result.current.restart()
    })

    // Assert
    expect(api.stopServer).toHaveBeenCalledTimes(1)
    expect(api.restartServer).toHaveBeenCalledTimes(1)
    expect(api.startServer).not.toHaveBeenCalled()
  })

  it('should surface a rejected action error and stay idle', async () => {
    // Arrange
    api.startServer.mockRejectedValue('script not found')
    const { result } = renderHook(() => useServerControl())
    await flush()

    // Act
    await act(async () => {
      await result.current.start()
    })

    // Assert
    expect(result.current.error).toBe('script not found')
    expect(result.current.busy).toBe(false)
  })

  it('should ignore a second action while one is in flight', async () => {
    // Arrange
    let resolveStart: (() => void) | null = null
    api.startServer.mockReturnValue(
      new Promise<void>((resolve) => {
        resolveStart = resolve
      }),
    )
    const { result } = renderHook(() => useServerControl())
    await flush()
    expect(result.current.busy).toBe(false)

    // Act
    await act(async () => {
      const first = result.current.start()
      const second = result.current.start()
      resolveStart?.()
      await Promise.all([first, second])
    })

    // Assert
    expect(api.startServer).toHaveBeenCalledTimes(1)
    expect(result.current.busy).toBe(false)
  })
})