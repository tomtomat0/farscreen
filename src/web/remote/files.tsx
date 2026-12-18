/** "Files" view: what is playing, transport controls, and the list of files with reordering. */
import type { JSX } from 'preact'
import { useEffect } from 'preact/hooks'
import type { Command } from '../../shared/commands.ts'
import type { MediaItem, MediaQueueState } from '../../shared/model.ts'
import type { RemoteState } from '../../shared/web.ts'
import {
  REPEAT_LABEL, PLAYBACK_LABEL, currentItem, formatTime, isPlaying, kindLabel, moveCommand, nextRepeat, positionAt,
} from './logic.ts'
import { Button, Icon, IconButton, MEDIA_ICON, Slider, useBox, useRemote } from './parts.tsx'

export function FilesView(p: { state: RemoteState }): JSX.Element {
  const queue = p.state.queue
  return (
    <div class="view-body">
      {queue.items.length === 0 ? (
        <section class="section">
          <div class="empty-card">
            <Icon name="files" size={28} />
            <p><strong>No files yet</strong></p>
            <p>Add videos, music or pictures on the computer: drag them onto the Farscreen panel or use Add files there. They show up here to play.</p>
          </div>
        </section>
      ) : (
        <div>
          <NowPlaying state={p.state} />
          <Queue queue={queue} />
        </div>
      )}
    </div>
  )
}

/** Re-renders every half second while something plays, so the position moves. */
function useTicker(active: boolean): number {
  const now = useBox(Date.now())
  useEffect(() => {
    if (!active) return
    const timer = setInterval(() => now.set(Date.now()), 500)
    return () => clearInterval(timer)
  }, [active])
  return active ? now.v : Date.now()
}

function NowPlaying(p: { state: RemoteState }): JSX.Element {
  const r = useRemote()
  const state = p.state
  const queue = state.queue
  const item = currentItem(queue)
  const playback = queue.playback
  const playing = isPlaying(playback)
  const now = useTicker(playback.state === 'playing')
  const position = positionAt(playback, r.view.playbackSeenAt, now)
  const duration = playback.durationSec ?? (item && item.durationSec !== undefined ? item.durationSec : null)
  const usingFiles = state.selectedSource !== null && state.selectedSource.kind === 'media'
  const run = (command: Command): void => void r.ctl.run(command)
  const live = usingFiles && playback.state === 'playing' && state.sessions.length > 0
  const canSeek = duration !== null && duration > 0 && playback.state !== 'idle'
  return (
    <section class={`card now-playing ${live ? 'is-live' : ''}`} aria-labelledby="now-title">
      <div class="now-head">
        <span class="now-icon"><Icon name={item ? MEDIA_ICON[item.kind] : 'files'} /></span>
        <div class="now-text">
          <p class="now-state">{item ? PLAYBACK_LABEL[playback.state] : 'Ready to play'}</p>
          <h2 id="now-title">{item ? item.title || item.name : 'Choose a file below'}</h2>
        </div>
      </div>
      {playback.state === 'error' && playback.error ? <p class="now-error">{playback.error}</p> : null}
      {!item || item.kind !== 'image' ? (
        <div class="seek">
          <Slider
            value={Math.floor(position)} max={canSeek && duration ? Math.floor(duration) : 0} step={1}
            label="Position" valueText={`${formatTime(position)} of ${formatTime(duration)}`}
            disabled={!canSeek}
            onCommit={v => run({ type: 'media.seek', positionSec: Math.max(0, v) })}
          />
          <div class="seek-times"><span>{formatTime(canSeek ? position : null)}</span><span>{formatTime(duration)}</span></div>
        </div>
      ) : null}
      <div class="transport">
        <IconButton
          icon={queue.repeat === 'one' ? 'repeatOne' : 'repeat'} label={REPEAT_LABEL[queue.repeat]} pressed={queue.repeat !== 'off'}
          class="toggle" onClick={() => run({ type: 'media.setRepeat', repeat: nextRepeat(queue.repeat) })}
        />
        <IconButton icon="previous" label="Previous" onClick={() => run({ type: 'media.previous' })} />
        <IconButton
          icon={playing ? 'pause' : 'play'} label={playing ? 'Pause' : 'Play'} class="big"
          onClick={() => {
            if (playing) run({ type: 'media.pause' })
            else if (playback.state === 'paused') run({ type: 'media.resume' })
            else run(item ? { type: 'media.play', itemId: item.id } : { type: 'media.play' })
          }}
        />
        <IconButton icon="next" label="Next" onClick={() => run({ type: 'media.next' })} />
        <IconButton
          icon="shuffle" label={queue.shuffle ? 'Shuffle on' : 'Shuffle off'} pressed={queue.shuffle} class="toggle"
          onClick={() => run({ type: 'media.setShuffle', shuffle: !queue.shuffle })}
        />
      </div>
      <div class="now-foot">
        <Subtitles queue={queue} item={item} />
        <Button icon="stop" class="quiet" disabled={playback.state === 'idle'} onClick={() => run({ type: 'media.stop' })}>Stop</Button>
      </div>
      {!usingFiles && state.sessions.length > 0 ? (
        <p class="hint">Screens show something else right now. Playing a file sends files instead.</p>
      ) : null}
    </section>
  )
}

function Subtitles(p: { queue: MediaQueueState; item: MediaItem | undefined }): JSX.Element {
  const ctl = useRemote().ctl
  const item = p.item
  if (!item || item.kind !== 'video' || item.subtitles.length === 0) return <span />
  return (
    <label class="select-wrap">
      <Icon name="subtitles" />
      <span class="visually-hidden">Subtitles</span>
      <select
        value={p.queue.subtitleId ?? ''}
        onChange={e => void ctl.run({ type: 'media.setSubtitle', subtitleId: e.currentTarget.value || null })}
      >
        <option value="">Subtitles off</option>
        {item.subtitles.map(s => <option key={s.id} value={s.id}>{s.label}</option>)}
      </select>
    </label>
  )
}

function Queue(p: { queue: MediaQueueState }): JSX.Element {
  const ctl = useRemote().ctl
  const editing = useBox(false)
  const confirmClear = useBox(false)
  useEffect(() => {
    if (!confirmClear.v) return
    const timer = setTimeout(() => confirmClear.set(false), 4000)
    return () => clearTimeout(timer)
  }, [confirmClear.v])
  return (
    <section class="section" aria-labelledby="queue-title">
      <div class="section-head">
        <h2 id="queue-title">Play list</h2>
        <Button class="quiet small" pressed={editing.v} onClick={() => editing.set(!editing.v)}>{editing.v ? 'Done' : 'Edit'}</Button>
      </div>
      <ol class="queue">
        {p.queue.items.map((item, index) => (
          <QueueRow key={item.id} item={item} index={index} queue={p.queue} editing={editing.v} />
        ))}
      </ol>
      {editing.v ? (
        <Button
          icon="remove" class={confirmClear.v ? 'danger' : 'quiet'}
          onClick={() => {
            if (!confirmClear.v) return confirmClear.set(true)
            confirmClear.set(false)
            editing.set(false)
            void ctl.run({ type: 'media.clear' })
          }}
        >
          {confirmClear.v ? 'Tap again to clear the list' : 'Clear the list'}
        </Button>
      ) : null}
    </section>
  )
}

function QueueRow(p: { item: MediaItem; index: number; queue: MediaQueueState; editing: boolean }): JSX.Element {
  const ctl = useRemote().ctl
  const item = p.item
  const queue = p.queue
  const name = item.title || item.name
  const current = item.id === queue.currentId
  const playing = current && isPlaying(queue.playback)
  const detail = [kindLabel(item.kind), item.durationSec ? formatTime(item.durationSec) : null, item.error ? 'Cannot be played' : null]
    .filter(Boolean)
    .join(' · ')
  const move = (step: -1 | 1): void => {
    const command = moveCommand(queue, item.id, step)
    if (command) void ctl.run(command)
  }
  return (
    <li class={`queue-row ${current ? 'is-current' : ''} ${playing ? 'is-live' : ''}`}>
      <button
        type="button" class="queue-main" disabled={p.editing} aria-current={current ? 'true' : undefined}
        aria-label={`Play ${name}`}
        onClick={() => void ctl.run({ type: 'media.play', itemId: item.id })}
      >
        <span class="queue-icon">{playing ? <span class="eq" aria-hidden="true"><i /><i /><i /></span> : <Icon name={MEDIA_ICON[item.kind]} />}</span>
        <span class="queue-text">
          <span class="queue-title">{name}</span>
          <span class="queue-detail">{detail}</span>
        </span>
      </button>
      {p.editing ? (
        <span class="queue-edit">
          <IconButton icon="up" label={`Move ${name} up`} disabled={p.index === 0} onClick={() => move(-1)} />
          <IconButton icon="down" label={`Move ${name} down`} disabled={p.index === queue.items.length - 1} onClick={() => move(1)} />
          <IconButton icon="remove" label={`Remove ${name}`} onClick={() => void ctl.run({ type: 'media.remove', itemId: item.id })} />
        </span>
      ) : null}
    </li>
  )
}
