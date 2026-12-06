import { act, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import Servers from './Servers'
import { api, resetApi } from '../test/api-stub'
import { makeServerStatus, makeSnapshot } from '../test/fixtures'
import { renderWithSnapshot } from '../test/snapshot-test-utils'
import { PLACEHOLDER } from '../types'

vi.mock('../lib/api', async () => {
  const { apiMock } = await import('../test/api-stub')
  return apiMock()
})

describe('Servers', () => {
  beforeEach(() => {
    resetApi()
  })

  it('should render the stopped state with a pid placeholder and the script path', async () => {
    // Arrange
    api.getServerStatus.mockResolvedValue(
      makeServerStatus({ scriptPath: '/home/user/llama.cpp/run-llama-models.sh' }),
    )

    // Act
    renderWithSnapshot(<Servers />, makeSnapshot())

    // Assert
    expect(await screen.findByText('Stopped')).toBeTruthy()
    expect(screen.getByText(PLACEHOLDER)).toBeTruthy()
    expect(screen.getByText('/home/user/llama.cpp/run-llama-models.sh')).toBeTruthy()
  })

  it('should render the running state with its pid and the snapshot health', async () => {
    // Arrange
    api.getServerStatus.mockResolvedValue(makeServerStatus({ state: 'running', pid: 4242 }))

    // Act
    renderWithSnapshot(<Servers />, makeSnapshot({ connection: 'connected' }))

    // Assert
    expect(await screen.findByText('Running')).toBeTruthy()
    expect(screen.getByText('4242')).toBeTruthy()
    expect(screen.getByText('Connected')).toBeTruthy()
  })

  it('should enable only Start while the process is stopped', async () => {
    // Arrange
    api.getServerStatus.mockResolvedValue(makeServerStatus({ state: 'stopped' }))

    // Act
    renderWithSnapshot(<Servers />, makeSnapshot())
    await screen.findByText('Stopped')

    // Assert
    expect(screen.getByRole('button', { name: 'Start' })).toBeTruthy()
    expect((screen.getByRole('button', { name: 'Start' }) as HTMLButtonElement).disabled).toBe(false)
    expect((screen.getByRole('button', { name: 'Stop' }) as HTMLButtonElement).disabled).toBe(true)
    expect((screen.getByRole('button', { name: 'Restart' }) as HTMLButtonElement).disabled).toBe(true)
  })

  it('should enable Stop and Restart and disable Start while the process is running', async () => {
    // Arrange
    api.getServerStatus.mockResolvedValue(makeServerStatus({ state: 'running', pid: 7 }))

    // Act
    renderWithSnapshot(<Servers />, makeSnapshot())
    await screen.findByText('Running')

    // Assert
    expect((screen.getByRole('button', { name: 'Start' }) as HTMLButtonElement).disabled).toBe(true)
    expect((screen.getByRole('button', { name: 'Stop' }) as HTMLButtonElement).disabled).toBe(false)
    expect((screen.getByRole('button', { name: 'Restart' }) as HTMLButtonElement).disabled).toBe(false)
  })

  it('should invoke server_start when Start is clicked', async () => {
    // Arrange
    api.getServerStatus.mockResolvedValue(makeServerStatus({ state: 'stopped' }))
    renderWithSnapshot(<Servers />, makeSnapshot())
    await screen.findByText('Stopped')

    // Act
    await userEvent.click(screen.getByRole('button', { name: 'Start' }))

    // Assert
    await waitFor(() => expect(api.startServer).toHaveBeenCalledTimes(1))
    expect(api.stopServer).not.toHaveBeenCalled()
    expect(api.restartServer).not.toHaveBeenCalled()
  })

  it('should disable all action buttons while an operation is in flight', async () => {
    // Arrange
    api.getServerStatus.mockResolvedValue(makeServerStatus({ state: 'running', pid: 7 }))
    let resolveStop: (() => void) | null = null
    api.stopServer.mockReturnValue(
      new Promise<void>((resolve) => {
        resolveStop = resolve
      }),
    )
    renderWithSnapshot(<Servers />, makeSnapshot())
    await screen.findByText('Running')

    // Act
    await userEvent.click(screen.getByRole('button', { name: 'Stop' }))
    await waitFor(() => expect(api.stopServer).toHaveBeenCalledTimes(1))

    // Assert — every action button is inert while the operation is in flight.
    expect((screen.getByRole('button', { name: 'Stop' }) as HTMLButtonElement).disabled).toBe(true)
    expect((screen.getByRole('button', { name: 'Restart' }) as HTMLButtonElement).disabled).toBe(true)
    expect((screen.getByRole('button', { name: 'Start' }) as HTMLButtonElement).disabled).toBe(true)

    // Let the pending operation settle so the test leaves no dangling promise.
    await act(async () => {
      resolveStop?.()
    })
  })

  it('should show the backend error when start fails', async () => {
    // Arrange
    api.getServerStatus.mockResolvedValue(makeServerStatus({ state: 'stopped' }))
    api.startServer.mockRejectedValue('script not found')
    renderWithSnapshot(<Servers />, makeSnapshot())
    await screen.findByText('Stopped')

    // Act
    await userEvent.click(screen.getByRole('button', { name: 'Start' }))

    // Assert
    expect(await screen.findByText('script not found')).toBeTruthy()
  })

  it('should save the edited script path through update_settings', async () => {
    // Arrange
    api.updateSettings.mockImplementation((config) => Promise.resolve(config))
    renderWithSnapshot(<Servers />, makeSnapshot())
    const input = await screen.findByLabelText('Script path')

    // Act
    await userEvent.clear(input)
    await userEvent.type(input, '/home/user/servers/run.sh')
    await userEvent.click(screen.getByRole('button', { name: 'Save path' }))

    // Assert
    await waitFor(() => expect(api.updateSettings).toHaveBeenCalledTimes(1))
    expect(api.updateSettings).toHaveBeenCalledWith(
      expect.objectContaining({
        scriptPath: '/home/user/servers/run.sh',
        serverUrl: 'http://localhost:8080',
      }),
    )
    expect(await screen.findByText('Script path saved.')).toBeTruthy()
  })

  it('should block saving an empty script path', async () => {
    // Arrange
    renderWithSnapshot(<Servers />, makeSnapshot())
    const input = await screen.findByLabelText('Script path')

    // Act
    await userEvent.clear(input)
    await userEvent.click(screen.getByRole('button', { name: 'Save path' }))

    // Assert
    expect(screen.getByText('Required')).toBeTruthy()
    expect(api.updateSettings).not.toHaveBeenCalled()
  })

  it('should surface the backend validation error for an invalid script path', async () => {
    // Arrange
    api.updateSettings.mockRejectedValue('script path must be absolute')
    renderWithSnapshot(<Servers />, makeSnapshot())
    const input = await screen.findByLabelText('Script path')

    // Act
    await userEvent.clear(input)
    await userEvent.type(input, 'relative/run.sh')
    await userEvent.click(screen.getByRole('button', { name: 'Save path' }))

    // Assert
    expect(await screen.findByText('script path must be absolute')).toBeTruthy()
  })

  it('should render output lines as plain text, never as markup', async () => {
    // Arrange
    api.getServerOutput.mockResolvedValue({
      lines: ['server listening on :8080', '<script>alert(1)</script>'],
    })

    // Act
    const { container } = renderWithSnapshot(<Servers />, makeSnapshot())

    // Assert — both lines live in one escaped text node inside <pre>.
    const pre = await waitFor(() => {
      const el = container.querySelector('pre')
      expect(el).toBeTruthy()
      return el as HTMLElement
    })
    expect(pre.textContent).toContain('server listening on :8080')
    expect(pre.textContent).toContain('<script>alert(1)</script>')
    // Text-only guarantee: no script element or injected HTML anywhere.
    expect(container.querySelector('pre script')).toBeNull()
    expect(pre.innerHTML).not.toContain('<script>')
  })
})