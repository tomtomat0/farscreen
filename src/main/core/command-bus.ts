import { REMOTE_ALLOWED, isInputCommand } from '../../shared/commands.ts'
import type { Command, CommandOrigin, CommandResult, CommandType } from '../../shared/commands.ts'
import { errorCode, errorMessage } from '../../shared/model.ts'
import type { Settings } from '../../shared/model.ts'
import type { CommandBus, CommandHandler, Logger } from './types.ts'

/**
 * Routes commands to the service that registered for their type and normalises the outcome.
 * Commands from phone remotes are checked against the allow-list first.
 */
export class AppCommandBus implements CommandBus {
  private handlers = new Map<CommandType, CommandHandler<any>>()
  private readonly log: Logger
  private readonly settings: () => Settings

  constructor(log: Logger, settings: () => Settings) {
    this.log = log.child('commands')
    this.settings = settings
  }

  register<T extends CommandType>(type: T, handler: CommandHandler<T>): void {
    if (this.handlers.has(type)) this.log.warn(`handler for "${type}" registered twice; the newer one wins`)
    this.handlers.set(type, handler)
  }

  async execute(command: Command, origin: CommandOrigin): Promise<CommandResult> {
    if (!command || typeof command !== 'object' || typeof (command as { type?: unknown }).type !== 'string') {
      return { ok: false, error: 'Malformed command.', errorCode: 'invalid' }
    }
    const type = command.type
    if (origin === 'remote') {
      const s = this.settings()
      if (!s.remoteEnabled || !REMOTE_ALLOWED.has(type)) {
        return { ok: false, error: 'This action is not available from a remote.', errorCode: 'invalid' }
      }
      if (isInputCommand(type) && !s.remoteInputEnabled) {
        return { ok: false, error: 'Remote input is switched off in Farscreen settings.', errorCode: 'invalid' }
      }
    }
    const handler = this.handlers.get(type)
    if (!handler) {
      this.log.warn(`no handler for command "${type}"`)
      return { ok: false, error: `Nothing handles "${type}".`, errorCode: 'internal' }
    }
    try {
      const result = await handler(command as never, origin)
      return result ?? { ok: true }
    } catch (err) {
      if (!isInputCommand(type)) this.log.warn(`command "${type}" failed: ${errorMessage(err)}`)
      return { ok: false, error: errorMessage(err), errorCode: errorCode(err) }
    }
  }
}
