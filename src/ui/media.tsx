/** The media queue: the player on the panel's front page and the sheet with the list of files. */
import type { JSX } from 'preact'
import { useState } from 'preact/hooks'
import type { MediaItem, RepeatMode } from '../shared/model.ts'
import { currentItem, formatSize, formatTime, positionAt } from './logic.ts'
import { Icon, IconButton, MEDIA_ICON, Sheet, Slider, useApp, useTicker } from './parts.tsx'

const NEXT_REPEAT: Record<RepeatMode, RepeatMode> = { off: 'all', all: 'one', one: 'off' }
const REPEAT_LABEL: Record<RepeatMode, string> = { off: 'Repeat: off', all: 'Repeat: all files', one: 'Repeat: this file' }

export function Player({ onOpenQueue }: { onOpenQueue(): void }): JSX.Element {
  const { state, run } = useApp()
  const { queue } = state
  const { playback } = queue
  const item = currentItem(queue)
  const playing = playback.state === 'playing' || playback.state === 'buffering' || playback.state === 'loading'
  const now = useTicker(playback.state === 'playing', 250)
  const [preview, setPreview] = useState<number | null>(null)

  if (!item) {
    return (
      <div class="screen empty">
        <Icon name="file" size={32} />
        <p>Drop video, music or pictures here, or choose them.</p>
        <button type="button" class="button on-screen" onClick={() => void run({ type: 'media.browse' })}>Choose files</button>
        {!state.panelPinned && <p class="small untitled">To drag files in, keep this panel open with the pin at the top first.</p>}
      </div>
    )
  }

  const loaded = queue.currentId === item.id
  const duration = (loaded ? playback.durationSec : null) ?? item.durationSec ?? null
  const position = loaded ? positionAt(playback, now) : 0
  const started = loaded && playback.state !== 'idle' && playback.state !== 'ended' && playback.state !== 'error'
  const index = queue.items.indexOf(item)
  const watched = state.sessions.some(s => s.state !== 'error')

  const toggle = (): void => {
    if (playing && started) void run({ type: 'media.pause' })
    else if (started) void run({ type: 'media.resume' })
    else void run({ type: 'media.play', itemId: item.id })
  }

  return (
    <div class="screen player">
      <div class="now">
        <Icon name={MEDIA_ICON[item.kind]} size={28} />
        <div class="now-text">
          <strong title={item.name}>{item.title || item.name}</strong>
          <span role="status">
            {playback.state === 'error' && loaded
              ? (playback.error ?? 'This file could not be played.')
              : playback.state === 'loading' ? 'Loading…'
              : playback.state === 'buffering' ? 'Buffering…'
              : !watched ? 'Choose a device below to start'
              : queue.items.length > 1 ? `File ${index + 1} of ${queue.items.length}` : item.kind === 'image' ? 'Picture' : formatSize(item.sizeBytes)}
          </span>
        </div>
      </div>

      {item.kind !== 'image' && (
        <div class="seek">
          <span class="time">{formatTime(preview ?? position)}</span>
          <Slider
            value={position} max={duration ?? 0} step={1} disabled={!started || !duration} label="Position"
            valueText={`${formatTime(preview ?? position)} of ${formatTime(duration)}`}
            onPreview={setPreview} onCommit={positionSec => void run({ type: 'media.seek', positionSec })}
          />
          <span class="time">{formatTime(duration)}</span>
        </div>
      )}

      <div class="transport" role="group" aria-label="Playback">
        <IconButton
          icon="shuffle" label={queue.shuffle ? 'Shuffle: on' : 'Shuffle: off'} pressed={queue.shuffle}
          onClick={() => void run({ type: 'media.setShuffle', shuffle: !queue.shuffle })}
        />
        <IconButton icon="previous" label="Previous" onClick={() => void run({ type: 'media.previous' })} />
        <IconButton
          icon={playing && started ? 'pause' : 'play'} label={playing && started ? 'Pause' : 'Play'} size={24} class="main" onClick={toggle}
        />
        <IconButton icon="next" label="Next" onClick={() => void run({ type: 'media.next' })} />
        <span class="repeat">
          <IconButton
            icon="repeat" label={REPEAT_LABEL[queue.repeat]} pressed={queue.repeat !== 'off'}
            onClick={() => void run({ type: 'media.setRepeat', repeat: NEXT_REPEAT[queue.repeat] })}
          />
          {queue.repeat === 'one' && <span class="badge" aria-hidden="true">1</span>}
        </span>
      </div>

      <div class="player-foot">
        {item.subtitles.length > 0 ? (
          <label class="subtitle">
            <span>Subtitles</span>
            <select
              value={loaded ? (queue.subtitleId ?? '') : ''} disabled={!loaded}
              onChange={e => void run({ type: 'media.setSubtitle', subtitleId: e.currentTarget.value || null })}
            >
              <option value="">Off</option>
              {item.subtitles.map(s => <option key={s.id} value={s.id}>{s.label}</option>)}
            </select>
          </label>
        ) : <span />}
        {started && (
          <button type="button" class="button on-screen" onClick={() => void run({ type: 'media.stop' })}>
            <Icon name="stop" size={14} /> Stop
          </button>
        )}
        <button type="button" class="button on-screen" onClick={onOpenQueue}>
          <Icon name="queue" size={16} /> File list
        </button>
      </div>
    </div>
  )
}

const DRAG_TYPE = 'application/x-farscreen-item'

export function QueueSheet({ onClose }: { onClose(): void }): JSX.Element {
  const { state, run } = useApp()
  const { items, currentId, playback } = state.queue
  const [dragged, setDragged] = useState<string | null>(null)
  const [over, setOver] = useState<number | null>(null)

  const move = (itemId: string, toIndex: number): void => {
    const from = items.findIndex(i => i.id === itemId)
    if (from >= 0 && toIndex >= 0 && toIndex < items.length && from !== toIndex) void run({ type: 'media.move', itemId, toIndex })
  }
  const finish = (): void => {
    setDragged(null)
    setOver(null)
  }

  return (
    <Sheet
      title="Files" onClose={onClose}
      action={<IconButton icon="add" label="Add files" onClick={() => void run({ type: 'media.browse' })} />}
    >
      {items.length === 0 ? (
        <div class="blank">
          <p>No files yet.</p>
          <p class="muted">Add video, music or pictures. They play one after the other on every device you send to.</p>
          <button type="button" class="button primary" onClick={() => void run({ type: 'media.browse' })}>Choose files</button>
        </div>
      ) : (
        <>
          <ol class="queue" onDragLeave={e => { if (!e.currentTarget.contains(e.relatedTarget as Node | null)) setOver(null) }}>
            {items.map((item, index) => (
              <li
                key={item.id}
                class={[item.id === currentId && 'current', dragged === item.id && 'dragged', over === index && dragged !== item.id && 'over'].filter(Boolean).join(' ')}
                draggable
                onDragStart={e => {
                  e.dataTransfer?.setData(DRAG_TYPE, item.id)
                  if (e.dataTransfer) e.dataTransfer.effectAllowed = 'move'
                  setDragged(item.id)
                }}
                onDragOver={e => {
                  if (!dragged) return
                  e.preventDefault()
                  setOver(index)
                }}
                onDrop={e => {
                  if (!dragged) return
                  e.preventDefault()
                  move(dragged, index)
                  finish()
                }}
                onDragEnd={finish}
              >
                <span class="grip"><Icon name="grip" size={16} /></span>
                <QueueItem item={item} current={item.id === currentId} playing={playback.state === 'playing'} onMove={by => move(item.id, index + by)} />
                <IconButton icon="up" label={`Move ${item.title || item.name} up`} size={16} disabled={index === 0} onClick={() => move(item.id, index - 1)} />
                <IconButton icon="down" label={`Move ${item.title || item.name} down`} size={16} disabled={index === items.length - 1} onClick={() => move(item.id, index + 1)} />
                <IconButton icon="remove" label={`Remove ${item.title || item.name}`} size={16} onClick={() => void run({ type: 'media.remove', itemId: item.id })} />
              </li>
            ))}
          </ol>
          <button type="button" class="button quiet" onClick={() => void run({ type: 'media.clear' })}>Remove all files</button>
        </>
      )}
    </Sheet>
  )
}

function QueueItem({ item, current, playing, onMove }: { item: MediaItem; current: boolean; playing: boolean; onMove(by: number): void }): JSX.Element {
  const { run } = useApp()
  const detail = item.error ?? [item.durationSec ? formatTime(item.durationSec) : null, formatSize(item.sizeBytes)].filter(Boolean).join(' · ')
  return (
    <button
      type="button" class="queue-item" disabled={!!item.error} aria-current={current ? 'true' : undefined} title={item.name}
      onClick={() => void run({ type: 'media.play', itemId: item.id })}
      onKeyDown={e => {
        if (!e.altKey || (e.key !== 'ArrowUp' && e.key !== 'ArrowDown')) return
        e.preventDefault()
        onMove(e.key === 'ArrowUp' ? -1 : 1)
      }}
    >
      <Icon name={current && playing ? 'play' : MEDIA_ICON[item.kind]} size={18} />
      <span class="row-text">
        <span class="row-name">{item.title || item.name}</span>
        <span class={item.error ? 'row-note bad' : 'row-note'}>{detail}</span>
      </span>
    </button>
  )
}
