import { ref } from "vue";
import { Channel, invoke } from "@tauri-apps/api/core";

// Chunk sizes ramp up: a short first chunk (one or two sentences) starts
// playback fast, and each later chunk streams while the earlier ones play.
const CHUNK_RAMP = [200, 800, 2000];
const MAX_CHUNK_CHARS = 3000;
// If the opening sentence is longer than this, split it at a clause boundary
// so the first request stays small.
const FIRST_SENTENCE_SPLIT_CHARS = 400;
const PREVIEW_CHARS = 80;
const CONTEXT_CHARS = 200;
const MEDIA_SOURCE_MIME = "audio/mpeg";
// Bluetooth outputs (AirPods) take a moment to wake up and swallow the first
// few hundred ms of audio, and ElevenLabs speech starts ~60ms in. A silent
// WebAudio stream wakes the output while the first request is in flight;
// playback waits until it has rendered this long (capped by the max wait).
const OUTPUT_WARMUP_SECONDS = 0.35;
const OUTPUT_WARMUP_MAX_WAIT_MS = 1200;

type SentenceSegmenterCtor = new (
  locale: string | undefined,
  options: { granularity: "sentence" }
) => { segment(text: string): Iterable<{ segment: string }> };

/** Messages the Rust `stream_tts_chunk` command sends over its channel. */
type StreamEvent = ArrayBuffer | { done: true };

/** One chunk's in-flight TTS stream. Bytes are buffered in `parts` until a
 * `sink` is attached, so the next chunk can be fetched while this one plays. */
interface ChunkFetch {
  parts: Uint8Array[];
  sink: ((bytes: Uint8Array) => void) | null;
  firstByte: Promise<void>;
  done: Promise<void>;
}

interface ChunkInfo {
  index: number;
  preview: string;
  // start time in <audio>.currentTime once buffered (set after stream completes)
  startSeconds: number;
}

export function useReadAloud() {
  const isPlaying = ref(false);
  const isPaused = ref(false);
  const isLoading = ref(false);
  const currentChunkIndex = ref(0);
  const totalChunks = ref(0);
  const chunkPreview = ref("");
  const error = ref("");

  let audioEl: HTMLAudioElement | null = null;
  let objectUrl: string | null = null;
  let mediaSource: MediaSource | null = null;
  let sourceBuffer: SourceBuffer | null = null;
  let abortController: AbortController | null = null;
  let chunks: string[] = [];
  let chunkInfos: ChunkInfo[] = [];
  let currentAudioId = "";
  let appendQueue: Uint8Array[] = [];
  let receivedFirstByte = false;
  let playbackRate = 1;
  let warmCtx: AudioContext | null = null;
  let timeUpdateHandler: (() => void) | null = null;
  let endedHandler: (() => void) | null = null;

  function chunkTarget(index: number): number {
    return CHUNK_RAMP[index] ?? MAX_CHUNK_CHARS;
  }

  /** Split into sentences, keeping each sentence's trailing whitespace so that
   * concatenating the pieces gives back the original text. */
  function sentences(text: string): string[] {
    // Intl.Segmenter isn't in this project's TS lib target, but WebKit has it.
    const Segmenter = (Intl as unknown as { Segmenter?: SentenceSegmenterCtor }).Segmenter;
    if (Segmenter) {
      const segmenter = new Segmenter(undefined, { granularity: "sentence" });
      return Array.from(segmenter.segment(text), (s) => s.segment);
    }
    return (text.match(/[^.!?\n]*(?:[.!?]+|\n)?\s*/g) || [text]).filter(Boolean);
  }

  /** Split a long opening sentence at the last clause boundary that keeps the
   * head within the first chunk's target. Returns null if there's none. */
  function splitAtClause(sentence: string, max: number): [string, string] | null {
    const re = /[,;:—–)]\s+/g;
    let cut = -1;
    for (let m = re.exec(sentence); m; m = re.exec(sentence)) {
      const end = m.index + m[0].length;
      if (end > max) break;
      if (end >= 40) cut = end;
    }
    return cut === -1 ? null : [sentence.slice(0, cut), sentence.slice(cut)];
  }

  function chunkText(text: string): string[] {
    const trimmed = text.trim();
    if (!trimmed) return [];

    const units = sentences(trimmed).flatMap((s) =>
      s.trim().length > MAX_CHUNK_CHARS ? splitByWords(s) : [s]
    );

    const out: string[] = [];
    let current = "";
    const flush = () => {
      const c = current.trim();
      if (c) out.push(c);
      current = "";
    };

    for (let unit of units) {
      if (out.length === 0 && !current.trim() && unit.trim().length > FIRST_SENTENCE_SPLIT_CHARS) {
        const parts = splitAtClause(unit, chunkTarget(0));
        if (parts) {
          current = parts[0];
          flush();
          unit = parts[1];
        }
      }
      if (current.trim() && (current + unit).trim().length > chunkTarget(out.length)) {
        flush();
      }
      current += unit;
    }
    flush();
    return out;
  }

  function splitByWords(text: string): string[] {
    const out: string[] = [];
    let current = "";
    for (const word of text.split(/\s+/)) {
      if (!word) continue;
      if (current.length + word.length + 1 > MAX_CHUNK_CHARS) {
        if (current) out.push(`${current} `);
        current = word;
      } else {
        current = current ? `${current} ${word}` : word;
      }
    }
    if (current) out.push(`${current} `);
    return out;
  }

  function preview(text: string): string {
    if (text.length <= PREVIEW_CHARS) return text;
    return `${text.slice(0, PREVIEW_CHARS)}…`;
  }

  function tail(text: string): string {
    return text.length <= CONTEXT_CHARS ? text : text.slice(text.length - CONTEXT_CHARS);
  }

  function head(text: string): string {
    return text.slice(0, CONTEXT_CHARS);
  }

  function setupMediaPipeline() {
    audioEl = new Audio();
    // Played explicitly once the output is warm (see playBytes).
    audioEl.autoplay = false;
    // Speed up client-side, keeping pitch natural. defaultPlaybackRate survives
    // the media element's load algorithm, which resets playbackRate.
    audioEl.preservesPitch = true;
    audioEl.defaultPlaybackRate = playbackRate;
    audioEl.playbackRate = playbackRate;
    mediaSource = new MediaSource();
    objectUrl = URL.createObjectURL(mediaSource);
    audioEl.src = objectUrl;

    return new Promise<void>((resolve, reject) => {
      if (!mediaSource) return reject(new Error("MediaSource not initialized"));
      mediaSource.addEventListener(
        "sourceopen",
        () => {
          if (!mediaSource) return reject(new Error("MediaSource closed"));
          try {
            sourceBuffer = mediaSource.addSourceBuffer(MEDIA_SOURCE_MIME);
            sourceBuffer.mode = "sequence";
            sourceBuffer.addEventListener("updateend", drainQueue);
            // Bytes may already be queued: the first request starts in parallel
            // with this setup.
            drainQueue();
            resolve();
          } catch (e) {
            reject(e);
          }
        },
        { once: true }
      );
    });
  }

  function drainQueue() {
    if (!sourceBuffer || sourceBuffer.updating) return;
    const next = appendQueue.shift();
    if (next) {
      try {
        sourceBuffer.appendBuffer(next);
      } catch (e) {
        console.error("[readaloud] appendBuffer failed:", e);
      }
    }
  }

  function appendBytes(bytes: Uint8Array) {
    appendQueue.push(bytes);
    drainQueue();
  }

  function attachTimeTracking() {
    if (!audioEl) return;
    timeUpdateHandler = () => {
      if (!audioEl) return;
      const t = audioEl.currentTime;
      // Find the latest chunk whose startSeconds <= t
      let idx = 0;
      for (let i = 0; i < chunkInfos.length; i++) {
        if (chunkInfos[i].startSeconds <= t) idx = i;
        else break;
      }
      if (idx !== currentChunkIndex.value) {
        currentChunkIndex.value = idx;
        chunkPreview.value = chunkInfos[idx]?.preview ?? "";
      }
    };
    endedHandler = () => {
      releaseOutput();
      isPlaying.value = false;
      isPaused.value = false;
      isLoading.value = false;
    };
    audioEl.addEventListener("timeupdate", timeUpdateHandler);
    audioEl.addEventListener("ended", endedHandler);
  }

  /** Start a silent output stream so the audio device (e.g. AirPods) is awake
   * by the time speech arrives. Kept running until read-aloud stops. */
  function warmOutput() {
    if (warmCtx) return;
    try {
      warmCtx = new AudioContext();
      const silence = warmCtx.createConstantSource();
      silence.offset.value = 0;
      silence.connect(warmCtx.destination);
      silence.start();
      warmCtx.resume().catch(() => undefined);
    } catch (e) {
      console.warn("[readaloud] output warm-up unavailable:", e);
      warmCtx = null;
    }
  }

  function releaseOutput() {
    if (!warmCtx) return;
    warmCtx.close().catch(() => undefined);
    warmCtx = null;
  }

  /** Resolve once the silent stream has been rendering for a moment. */
  function outputReady(): Promise<void> {
    const deadline = performance.now() + OUTPUT_WARMUP_MAX_WAIT_MS;
    return new Promise((resolve) => {
      const check = () => {
        if (
          !warmCtx ||
          warmCtx.state === "closed" ||
          warmCtx.currentTime >= OUTPUT_WARMUP_SECONDS ||
          performance.now() >= deadline
        ) {
          resolve();
          return;
        }
        setTimeout(check, 15);
      };
      check();
    });
  }

  /** Append bytes to the player, and start playback on the very first byte. */
  function playBytes(bytes: Uint8Array) {
    appendBytes(bytes);
    if (!receivedFirstByte) {
      receivedFirstByte = true;
      const el = audioEl;
      outputReady().then(() => {
        if (!el || el !== audioEl) return; // stopped or restarted meanwhile
        isLoading.value = false;
        if (el.paused && !isPaused.value) {
          el.play().catch((e) => console.error("[readaloud] play() failed:", e));
        }
      });
    }
  }

  /** Start streaming chunk `index` from the Rust side (which also caches it to
   * disk for history replay). */
  function fetchChunk(index: number, session: number, signal: AbortSignal): ChunkFetch {
    let resolveFirst!: () => void;
    let resolveDone!: () => void;
    let rejectDone!: (e: unknown) => void;
    const job: ChunkFetch = {
      parts: [],
      sink: null,
      firstByte: new Promise<void>((r) => (resolveFirst = r)),
      done: new Promise<void>((res, rej) => {
        resolveDone = res;
        rejectDone = rej;
      }),
    };
    // A prefetched chunk can fail before anyone awaits it; the error still
    // surfaces when the loop reaches it.
    job.done.catch(() => undefined);

    const channel = new Channel<StreamEvent>();
    channel.onmessage = (msg) => {
      if (msg instanceof ArrayBuffer) {
        if (msg.byteLength === 0) return;
        const bytes = new Uint8Array(msg);
        if (job.sink) job.sink(bytes);
        else job.parts.push(bytes);
        resolveFirst();
      } else if (msg && "done" in msg) {
        resolveFirst();
        resolveDone();
      }
    };
    signal.addEventListener(
      "abort",
      () => {
        resolveFirst();
        resolveDone();
      },
      { once: true }
    );

    invoke("stream_tts_chunk", {
      request: {
        session,
        audioId: currentAudioId,
        chunkIndex: index,
        text: chunks[index],
        previousText: index > 0 ? tail(chunks[index - 1]) : null,
        nextText: index + 1 < chunks.length ? head(chunks[index + 1]) : null,
      },
      onEvent: channel,
    }).catch((e) => {
      resolveFirst();
      rejectDone(e);
    });

    return job;
  }

  /** Play every chunk in order, keeping one chunk prefetched ahead of the one
   * currently streaming into the player. */
  async function runPipeline(session: number, signal: AbortSignal, first: ChunkFetch) {
    let current: ChunkFetch | null = first;
    for (let i = 0; i < chunks.length && current; i++) {
      if (signal.aborted) return;

      // Hand over whatever arrived while this chunk was waiting its turn.
      for (const part of current.parts) playBytes(part);
      current.parts = [];
      current.sink = playBytes;

      // Once this chunk is flowing, start the next one in the background.
      let next: ChunkFetch | null = null;
      if (i + 1 < chunks.length) {
        await current.firstByte;
        if (signal.aborted) return;
        next = fetchChunk(i + 1, session, signal);
      }

      await current.done;
      if (signal.aborted) return;

      // Record where this chunk ends so we know where the *next* one starts.
      await waitForQueueDrain();
      if (sourceBuffer && sourceBuffer.buffered.length > 0) {
        const endTime = sourceBuffer.buffered.end(sourceBuffer.buffered.length - 1);
        const info = chunkInfos[i + 1];
        if (info) info.startSeconds = endTime;
      }
      current = next;
    }
  }

  function waitForQueueDrain(): Promise<void> {
    return new Promise((resolve) => {
      const check = () => {
        if (appendQueue.length === 0 && sourceBuffer && !sourceBuffer.updating) {
          resolve();
          return;
        }
        setTimeout(check, 20);
      };
      check();
    });
  }

  async function start(text: string): Promise<string> {
    error.value = "";
    await stop();

    chunks = chunkText(text);
    if (chunks.length === 0) {
      error.value = "Clipboard is empty";
      throw new Error(error.value);
    }

    chunkInfos = chunks.map((c, i) => ({
      index: i,
      preview: preview(c),
      startSeconds: 0,
    }));

    totalChunks.value = chunks.length;
    currentChunkIndex.value = 0;
    chunkPreview.value = chunkInfos[0].preview;
    isPlaying.value = true;
    isPaused.value = false;
    isLoading.value = true;
    currentAudioId = Date.now().toString();

    receivedFirstByte = false;
    warmOutput();

    abortController = new AbortController();
    const { signal } = abortController;

    let session: number;
    try {
      session = await invoke<number>("begin_tts_session");
    } catch (e) {
      error.value = `Failed to start read aloud: ${e}`;
      isPlaying.value = false;
      isLoading.value = false;
      throw e;
    }

    // Fire the first request before setting up the player: the network round
    // trip dominates, so the MediaSource setup happens while we wait.
    const first = fetchChunk(0, session, signal);

    try {
      await setupMediaPipeline();
      attachTimeTracking();
    } catch (e) {
      error.value = `Failed to initialize audio: ${e}`;
      await stop();
      throw e;
    }

    (async () => {
      try {
        await runPipeline(session, signal, first);
        if (signal.aborted) return;
        // All bytes appended — close MediaSource so 'ended' fires when playback finishes
        await waitForQueueDrain();
        if (mediaSource && mediaSource.readyState === "open") {
          try {
            mediaSource.endOfStream();
          } catch {
            /* ignore */
          }
        }
      } catch (e: unknown) {
        if (signal.aborted) return;
        const msg = e instanceof Error ? e.message : String(e);
        console.error("[readaloud] stream error:", e);
        error.value = msg;
        await stop();
      }
    })();

    return currentAudioId;
  }

  async function stop() {
    isPlaying.value = false;
    isPaused.value = false;
    isLoading.value = false;

    if (abortController) {
      abortController.abort();
      abortController = null;
      // Stop the Rust-side downloads too. Awaited so a following start()'s
      // begin_tts_session can't be processed before this cancel.
      await invoke("cancel_tts").catch(() => undefined);
    }

    releaseOutput();

    if (audioEl) {
      if (timeUpdateHandler) audioEl.removeEventListener("timeupdate", timeUpdateHandler);
      if (endedHandler) audioEl.removeEventListener("ended", endedHandler);
      try {
        audioEl.pause();
      } catch {
        /* ignore */
      }
      audioEl.src = "";
      audioEl = null;
    }
    if (objectUrl) {
      URL.revokeObjectURL(objectUrl);
      objectUrl = null;
    }
    timeUpdateHandler = null;
    endedHandler = null;

    if (sourceBuffer) {
      sourceBuffer.removeEventListener("updateend", drainQueue);
      sourceBuffer = null;
    }
    if (mediaSource) {
      try {
        if (mediaSource.readyState === "open") mediaSource.endOfStream();
      } catch {
        /* ignore */
      }
      mediaSource = null;
    }
    appendQueue = [];
  }

  /** Set the playback speed; applies to the current read-aloud right away. */
  function setSpeed(rate: number) {
    if (!Number.isFinite(rate) || rate <= 0) return;
    playbackRate = rate;
    if (audioEl) {
      audioEl.defaultPlaybackRate = rate;
      audioEl.playbackRate = rate;
    }
  }

  invoke<number>("get_readaloud_speed")
    .then(setSpeed)
    .catch(() => undefined);

  function pause() {
    if (audioEl && isPlaying.value && !isPaused.value) {
      audioEl.pause();
      isPaused.value = true;
    }
  }

  function resume() {
    if (audioEl && isPaused.value) {
      audioEl.play().catch((e) => console.error("[readaloud] resume play() failed:", e));
      isPaused.value = false;
    }
  }

  function skipTo(chunkIndex: number) {
    if (!audioEl) return;
    if (chunkIndex < 0 || chunkIndex >= chunkInfos.length) return;
    const info = chunkInfos[chunkIndex];
    // If the chunk hasn't been buffered yet, its startSeconds is 0 (default) for indices > 0
    if (chunkIndex > 0 && info.startSeconds === 0) return;
    audioEl.currentTime = info.startSeconds;
    currentChunkIndex.value = chunkIndex;
    chunkPreview.value = info.preview;
  }

  function prev() {
    skipTo(currentChunkIndex.value - 1);
  }

  function next() {
    skipTo(currentChunkIndex.value + 1);
  }

  function cleanup() {
    stop().catch(() => undefined);
  }

  return {
    isPlaying,
    isPaused,
    isLoading,
    currentChunkIndex,
    totalChunks,
    chunkPreview,
    error,
    start,
    stop,
    pause,
    resume,
    prev,
    next,
    cleanup,
    setSpeed,
  };
}
