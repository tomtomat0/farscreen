/** Turns an EngineInput into the frame source and audio node a pipeline consumes. */
import type { EngineInput, PlayerAction, PlayerState } from '../shared/engine.ts'
import { systemAudio } from './audio.ts'
import { acquireDesktop } from './desktop.ts'
import type { FrameSource } from './frame-source.ts'
import { acquirePlayer } from './player.ts'
import { EngineError, log } from './util.ts'

export interface InputNeeds {
  /** Null = no picture wanted. */
  fps: number | null
  /** Null = no sound wanted. */
  audio: { muteLocal: boolean } | null
}

export interface InputEvents {
  onEnded(reason: string): void
  onPlayer(state: PlayerState): void
}

export interface InputLease {
  video: FrameSource | null
  audio: AudioNode | null
  player: ((action: PlayerAction) => void) | null
  /** Idempotent. */
  release(): void
}

export async function acquireInput(input: EngineInput, needs: InputNeeds, events: InputEvents): Promise<InputLease> {
  const undo: Array<() => void> = []
  const lease: InputLease = {
    video: null,
    audio: null,
    player: null,
    release: () => {
      for (const step of undo.splice(0)) step()
    },
  }
  try {
    if (input.kind === 'player') {
      // A fresh object per lease: the player tells its users apart by identity.
      const held = await acquirePlayer(input.url, input.hasVideo, { onPlayer: state => events.onPlayer(state) })
      undo.push(held.release)
      if (input.hasVideo && needs.fps !== null) lease.video = held.frames
      if (needs.audio) lease.audio = held.audio
      lease.player = held.act
      return lease
    }
    if (input.kind === 'desktop' && needs.fps !== null) {
      const held = await acquireDesktop(input.sourceId, { fps: needs.fps, onEnded: reason => events.onEnded(reason) })
      undo.push(held.release)
      lease.video = held.frames
    }
    if (needs.audio && (input.kind === 'audio' || input.audio)) {
      const key = {}
      undo.push(() => systemAudio.release(key))
      // A picture without sound is still useful; "computer audio" without sound is not.
      lease.audio = await systemAudio.acquire(key, needs.audio.muteLocal, input.kind === 'audio').catch(err => {
        log('warn', 'loopback capture failed', err)
        throw new EngineError('Computer audio could not be captured. Check that a sound output is connected.')
      })
    }
    return lease
  } catch (err) {
    lease.release()
    throw err
  }
}
