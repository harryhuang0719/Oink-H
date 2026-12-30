import { useCallback, useEffect, useRef, useState } from 'react';
import { Button, OinkProvider } from 'oink-ui';
import { getCurrentWebviewWindow } from '@tauri-apps/api/webviewWindow';
import { setLanguage, tr, useLanguage } from '../i18n';
import { DEFAULT_ACCENT } from '../settings/appearance';
import { shell } from '../api/client';
import { revealWhenReady } from '../window/ready';
import { viewer, type ResolutionRequest } from './api';
import { shareErrorText } from './errors';
import { adaptiveResolution, fixedResolutions, resolutionOptions } from './extendScreen';
import { DisplayMonitor } from './DisplayMonitor';
import { PLAYBACK_WINDOW_MS, PRESENTED_WINDOW_MS, presentedSampler } from './presented';
import { receiveWindow } from './receiver';
import {
  frameMatchesGeometry, newerNativeStatus, pictureRect,
  type NativeStatus, type ViewerTransport, type WindowSession,
} from './types';
import './window-share.css';

const transportEpoch = (session: WindowSession | null) => session?.workspace?.transport_epoch ?? 0;
const terminal = (session: WindowSession | null) => session?.state === 'closed' || session?.state === 'failed';

function retainOffer(previous: WindowSession | null, next: WindowSession): WindowSession {
  const before = transportEpoch(previous);
  const epoch = transportEpoch(next);
  if (previous && (next.id !== previous.id || next.peer !== previous.peer || next.direction !== previous.direction
    || terminal(previous) || (epoch !== 0 && epoch < before))) return previous;
  if (terminal(next)) return { ...next, offer_sdp: null };
  if (previous && ((before === 0) !== (epoch === 0)
    || next.geometry.revision < previous.geometry.revision
    || (next.state === 'reconnecting' && (epoch === 0 || (before === epoch && previous.state !== 'reconnecting')))
    || (next.state === 'connecting' && before === epoch && previous.state === 'ready')
    || (next.state === 'ready' && previous.state === 'ready' && before === epoch
      && next.geometry.revision === previous.geometry.revision && previous.geometry.rtp_timestamp != null
      && next.geometry.rtp_timestamp !== previous.geometry.rtp_timestamp))) return previous;
  if (next.state === 'reconnecting') return { ...next, offer_sdp: null };
  // Ready clears SDP. Keep the offer only within this receiver's epoch.
  return previous?.offer_sdp && before === epoch ? { ...next, offer_sdp: previous.offer_sdp } : next;
}

type Choice = { value: ViewerTransport; epoch: number };
const preferenceKey = (peer: string) => `oink.viewer.resolution.${peer}`;

function savedResolution(peer: string): ViewerTransport | undefined {
  try {
    const saved = localStorage.getItem(preferenceKey(peer));
    return resolutionOptions().find(option => option.value === saved)?.value;
  } catch { return undefined; } // A WebView may block persistent storage.
}

function remember(peer: string, value: ViewerTransport) {
  try { localStorage.setItem(preferenceKey(peer), value); }
  catch { /* The live selection still applies without storage. */ }
}

function RecoveryStatus({ waitingForPicture }: { waitingForPicture: boolean }) {
  // The agent owns the only expiry clock. Delay just the notice, never
  // input withdrawal or Stop, and keep it mounted across replacement offers.
  const [shown, setShown] = useState(false);
  useEffect(() => {
    const timer = setTimeout(() => setShown(true), 300);
    return () => clearTimeout(timer);
  }, []);
  if (!shown) return null;
  return <div className="window-viewer__status" role="status">
    <strong>{waitingForPicture ? tr('正在恢复扩展屏画面…') : tr('正在重新连接扩展屏…')}</strong>
    <div>
      <p>{tr('画面恢复前，键鼠控制已暂停。')}</p>
      {!waitingForPicture && <p className="window-viewer__detail">{tr('桌面最多保留 30 秒，旧版本可能提前结束。')}</p>}
    </div>
  </div>;
}

export function ViewerApp() {
  const language = useLanguage();
  const [session, setSession] = useState<WindowSession | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [playing, setPlaying] = useState(false);
  const [started, setStarted] = useState(false);
  const [hidden, setHidden] = useState(document.hidden);
  const [presentedRevision, setPresentedRevision] = useState(0);
  const [inputCompatible, setInputCompatible] = useState(true);
  const [fullscreen, setFullscreen] = useState(false);
  const [pinned, setPinned] = useState(false);
  const [pinBusy, setPinBusy] = useState(false);
  const [pinFailed, setPinFailed] = useState(false);
  const chromeBusy = useRef(false);
  const [choice, setChoice] = useState<Choice | null>(null);
  const [rate, setRate] = useState<{ revision: number; fps: number } | null>(null);
  const sequence = useRef(0);
  const [switchFailed, setSwitchFailed] = useState(false);
  // Who receives the stream: unknown until attached, then the window itself
  // (a native picture above this page) or this page's own receiver.
  const [receiver, setReceiver] = useState<'native' | 'page' | null>(null);
  const [nativeStatus, setNativeStatus] = useState<NativeStatus | null>(null);
  const [interrupted, setInterrupted] = useState(false);
  const [restoredEpoch, setRestoredEpoch] = useState(0);
  const closing = useRef(false);
  const mediaEpoch = useRef<number | null>(null);
  const page = useRef<AbortController | null>(null);
  const epoch = transportEpoch(session);
  const ended = terminal(session);
  const native = receiver === 'native';
  const waiting = session?.state === 'reconnecting' || interrupted || (native && !!nativeStatus?.transport_error && epoch !== 0);
  const showing = !waiting && (native ? !!nativeStatus?.playing && !nativeStatus.error : playing);
  const shownRevision = native ? nativeStatus?.presented_revision ?? 0 : presentedRevision;
  // A later resize, minimize or buffering pause is not another link loss.
  // Only the first matching picture completes the visible rejoin for this epoch.
  const restored = session?.state === 'ready' && showing && session.geometry.rtp_timestamp != null
    && ((!native && !inputCompatible) || shownRevision === session.geometry.revision);
  const reconnecting = !ended && !error && (waiting || (epoch > 1 && restoredEpoch !== epoch && !restored));
  useEffect(() => {
    if (epoch > 1 && restored) setRestoredEpoch(epoch);
  }, [epoch, restored]);
  const video = useRef<HTMLVideoElement>(null);
  const stage = useRef<HTMLDivElement>(null);
  const changeFullscreen = useCallback((next: boolean) => {
    if (chromeBusy.current) return;
    chromeBusy.current = true;
    setSwitchFailed(false);
    void viewer.fullscreen(next).then(() => {
      setFullscreen(next);
      if (next) { setPinned(false); setPinFailed(false); }
    }).catch(() => setSwitchFailed(true)).finally(() => { chromeBusy.current = false; });
  }, []);
  const togglePin = () => {
    if (chromeBusy.current || closing.current || fullscreen || reconnecting || session?.state !== 'ready') return;
    chromeBusy.current = true;
    setPinBusy(true);
    setPinFailed(false);
    void viewer.pin(!pinned, epoch).then(applied => {
      setPinned(applied);
      if (applied === pinned) setPinFailed(true);
    }).catch(() => setPinFailed(true)).finally(() => {
      chromeBusy.current = false;
      setPinBusy(false);
    });
  };
  const { toolbar, overlay, setControls, focusProps } = useToolbar(fullscreen, receiver === 'native',
    ended || reconnecting || !!error || switchFailed, changeFullscreen);
  const lastFrame = useRef<{ width: number; height: number; rtpTimestamp?: number } | null>(null);
  const state = useRef({ session, playing: showing, error, presentedRevision: shownRevision, choice, native, overlay });
  state.current = { session, playing: showing, error, presentedRevision: shownRevision, choice, native, overlay };

  const publishBounds = useCallback(() => {
    const element = video.current;
    const { session: current, playing: ready, error: failure, presentedRevision: revision, native: nativePicture } = state.current;
    const selected = state.current.choice;
    if (!element || !current || !selected) return;
    const box = element.getBoundingClientRect();
    const area = (stage.current ?? element).getBoundingClientRect();
    const rect = pictureRect({ x: box.x, y: box.y, width: box.width, height: box.height },
      element.videoWidth || current.geometry.width, element.videoHeight || current.geometry.height);
    if (!rect) return;
    // innerWidth and innerHeight round fractional CSS pixels before DPI conversion.
    const viewport = document.documentElement.getBoundingClientRect();
    void viewer.bounds({ rect, viewport_width: viewport.width || window.innerWidth, viewport_height: viewport.height || window.innerHeight,
      overlay_height: state.current.overlay ? toolbar.current?.getBoundingClientRect().height ?? 0 : 0,
      geometry_revision: current.geometry.revision,
      media_ready: mediaEpoch.current === transportEpoch(current) && ready && !failure && !state.current.overlay
        && document.visibilityState === 'visible' && current.workspace?.visible !== false
        && revision === current.geometry.revision && current.state === 'ready' && current.geometry.rtp_timestamp != null
        // A native picture reports its revision only for a picture of the geometry's size.
        && (nativePicture || (lastFrame.current !== null && element.videoWidth === current.geometry.width
          && element.videoHeight === current.geometry.height)),
      stage_width: area.width, stage_height: area.height, transport: selected.value,
      control_epoch: selected.epoch, sequence: ++sequence.current,
    }).catch(() => { /* A closing native window has already released its input. */ });
  }, []);

  const retire = useCallback(() => {
    // Invalidate callbacks synchronously: a queued play(), ICE completion or
    // frame callback can run before React has cleaned up the previous effect.
    mediaEpoch.current = null;
    page.current?.abort();
    page.current = null;
    lastFrame.current = null;
    setReceiver(null);
    setNativeStatus(null);
    setRate(null);
    setPlaying(false);
    setStarted(false);
    setPresentedRevision(0);
    setInputCompatible(true);
    setInterrupted(false);
  }, []);

  const failed = useCallback((epoch: number) => {
    if (mediaEpoch.current !== epoch || closing.current) return;
    retire();
    setError(tr('窗口连接已中断'));
    void (epoch ? viewer.stop(false, epoch) : viewer.stop(false)).catch(() => {});
  }, [retire]);

  useEffect(() => {
    let stopped = false;
    const listeners: (() => void)[] = [];
    let current: WindowSession | null = null;
    let pendingSession: WindowSession | null = null;
    const pending: { request?: ResolutionRequest } = {};
    let status: NativeStatus | null = null;
    let controlEpoch = 0;
    let attaching: number | undefined;
    let reclaimed: number | undefined;
    const { __OINK_WINDOW_GENERATION__: generation, __OINK_VIEWER_PEER__: peer } = window as Window & {
      __OINK_WINDOW_GENERATION__?: number;
      __OINK_VIEWER_PEER__?: string;
    };
    const stopReveal = revealWhenReady(() => { void shell.ready(); });
    document.documentElement.dataset.view = 'viewer';
    const applyRequest = (request: ResolutionRequest, fromAttach = false) => {
      if (!current?.workspace || !current.display || current.id !== request.session_id
        || terminal(current) || current.state === 'reconnecting' || request.generation !== generation
        || (fromAttach ? request.epoch !== controlEpoch : request.epoch <= controlEpoch)
        || !resolutionOptions().some(option => option.value === request.resolution)) return false;
      controlEpoch = request.epoch;
      remember(current.peer, request.resolution);
      setChoice({ value: request.resolution, epoch: controlEpoch });
      return true;
    };
    const picture = (next: NativeStatus) => {
      const epoch = next.transport_epoch ?? 0;
      if (current && (terminal(current) || current.state === 'reconnecting' || epoch !== transportEpoch(current))) return;
      if (status && (status.transport_epoch ?? 0) > epoch) return;
      status = newerNativeStatus((status?.transport_epoch ?? 0) === epoch ? status : null, next);
      if (current) setNativeStatus(status);
    };
    const attach = async (expected?: number) => {
      if (expected && (attaching === expected || mediaEpoch.current === expected)) return;
      attaching = expected;
      const observed = current;
      // A resumed transport reuses this window's live choice, even when the
      // WebView could not save it. Never reveal or focus the HWND again.
      const initial = state.current.choice?.value ?? (peer ? savedResolution(peer) : undefined);
      const attached = await (expected ? viewer.attach(initial, expected) : viewer.attach(initial)).catch(() => {
        if (stopped || closing.current || (expected && (expected !== transportEpoch(current) || terminal(current)))) return;
        // No attachment was granted. A late or superseded attach must
        // never stop the receiver which actually owns this epoch. A fresh
        // agent snapshot may authorize another attempt.
        attaching = undefined;
        // A newer snapshot may have arrived *during* the failed claim,
        // when changed() correctly deduplicated it. Consume it once, only
        // if this window still owns that exact offer and got no receiver.
        if (expected && reclaimed !== expected && current !== observed && current
          && (current.state === 'ready' || (current.state === 'connecting' && current.offer_sdp))) {
          reclaimed = expected;
          void attach(expected);
          return;
        }
        setError(tr('无法打开共享窗口'));
      });
      if (!attached || stopped || closing.current) return;
      if (expected && (expected !== transportEpoch(current) || terminal(current) || !current
        || expected !== transportEpoch(attached.session) || current.id !== attached.session.id
        || current.peer !== attached.session.peer || current.direction !== attached.session.direction)) return;
      setLanguage(attached.language);
      if (!expected) {
        setFullscreen(!!attached.fullscreen);
        setPinned(!!attached.pinned);
      }
      const snapshot = attached.session;
      if (!current) {
        current = pendingSession ? retainOffer(snapshot, pendingSession) : snapshot;
        pendingSession = null;
      } else if (snapshot.state === 'ready' && current.state !== 'ready') {
        current = retainOffer(current, snapshot);
      }
      setSession(current);
      if (terminal(current)) return;
      const epoch = transportEpoch(current);
      if (epoch !== transportEpoch(snapshot) || (snapshot.state === 'reconnecting' && current.state !== 'reconnecting')) {
        if ((current.state === 'connecting' && current.offer_sdp) || current.state === 'ready') void attach(epoch);
        return;
      }
      if (current.state !== 'reconnecting') {
        mediaEpoch.current = epoch;
        setError(null);
        if (attached.native) picture(attached.native);
        setReceiver(attached.native ? 'native' : 'page');
      }
      const requested = attached.resolution_request;
      controlEpoch = attached.control_epoch ?? 0;
      if (pending.request && applyRequest(pending.request)) return;
      if (requested && applyRequest(requested, true)) return;
      const saved = current.display ? (current.peer === peer ? initial : savedResolution(current.peer)) : undefined;
      const fallback = current.workspace?.enhanced ? current.workspace.resolution : 'fixed_1200p';
      const selected = controlEpoch;
      setChoice(previous => ({ value: previous?.value ?? saved ?? fallback, epoch: selected }));
    };
    const changed = (next: WindowSession) => {
      if (closing.current) return;
      if (!current) {
        pendingSession = retainOffer(pendingSession, next);
        return;
      }
      const previous = current;
      current = retainOffer(previous, next);
      if (current === previous) return;
      const replaced = transportEpoch(current) !== transportEpoch(previous);
      if (terminal(current) || replaced) {
        retire();
        status = null;
        pending.request = undefined;
        if (!terminal(current)) setError(null);
      }
      if (current.workspace?.visible === false) {
        lastFrame.current = null;
        setPresentedRevision(0);
        setRate(null);
      }
      setSession(current);
      // A minimized native receiver can answer before JS wakes. In that
      // case Ready itself is the first observed snapshot of the new epoch;
      // only the owning HWND may supply the already-running receiver.
      if (transportEpoch(current) > 1 && !terminal(current)
        && ((current.state === 'connecting' && current.offer_sdp) || current.state === 'ready')) {
        void attach(transportEpoch(current));
      }
    };
    void (async () => {
      const webview = getCurrentWebviewWindow();
      const listen = async <T,>(name: string, receive: (payload: T) => void) => {
        const off = await webview.listen<T>(name, event => { if (!stopped) receive(event.payload); });
        if (stopped) off();
        else listeners.push(off);
      };
      await Promise.all([
        listen<WindowSession>('viewer-session', changed),
        listen<NativeStatus>('viewer-native', picture),
        listen<[number, number, number]>('viewer-rate', ([revision, fps, epoch]) => {
          if (!document.hidden && current?.state === 'ready' && current.workspace?.visible !== false
            && current.geometry.revision === revision && mediaEpoch.current === epoch) setRate({ revision, fps });
        }),
        listen<boolean>('viewer-toolbar', setControls),
        listen<ResolutionRequest>('viewer-resolution', request => {
          if (current && mediaEpoch.current !== null) applyRequest(request);
          else if (request.generation === generation && (!pending.request || request.epoch > pending.request.epoch)) {
            pending.request = request;
          }
        }),
      ]);
      if (!stopped && !closing.current) await attach();
    })().catch(() => { if (!stopped) setError(tr('无法打开共享窗口')); });
    return () => {
      stopped = true;
      mediaEpoch.current = null;
      page.current?.abort();
      stopReveal();
      listeners.forEach(off => off());
    };
  }, [setControls, retire]);

  const switchToWindows = useCallback(() => {
    setSwitchFailed(false);
    void viewer.minimize().catch(() => { setControls(true); setSwitchFailed(true); });
  }, []);
  useEffect(() => {
    if (ended) return;
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== 'F8' || event.altKey || event.ctrlKey || event.shiftKey || event.metaKey) return;
      event.preventDefault();
      if (!event.repeat) switchToWindows();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [ended, switchToWindows]);

  useEffect(() => {
    const element = video.current;
    if (receiver !== 'page' || !element || !session?.id || ended || waiting) return;
    if (typeof element.requestVideoFrameCallback !== 'function') {
      setInputCompatible(false);
      return;
    }
    let stopped = false;
    let callback = 0;
    // Never combine samples across a resize, a new attachment or a pause.
    const enhanced = !!session.workspace?.enhanced;
    const sampler = presentedSampler();
    const report = setInterval(() => {
      const { session: current, presentedRevision: revision, choice } = state.current;
      if (mediaEpoch.current !== epoch || !current || !choice || document.hidden || current.workspace?.visible === false
        || current.geometry.revision !== session.geometry.revision
        || (enhanced && (current.state !== 'ready' || revision !== current.geometry.revision))) return;
      const rate = sampler.flush(performance.now());
      if (!rate || rate.window_ms < 100) return;
      if (revision) setRate({ revision, fps: Math.round(rate.presented_frames * 1000 / rate.window_ms) });
      void viewer.stats({ ...rate, revision, control_epoch: choice.epoch })
        .catch(() => { /* A closing viewer drops its last window. */ });
    }, enhanced ? PLAYBACK_WINDOW_MS : PRESENTED_WINDOW_MS);
    const presented = (now: number, metadata: VideoFrameCallbackMetadata) => {
      if (stopped || mediaEpoch.current !== epoch) return;
      const current = state.current.session;
      const frame = metadata;
      const visible = !document.hidden && current?.workspace?.visible !== false;
      const revision = visible && current && frameMatchesGeometry(current.geometry, frame) ? current.geometry.revision : 0;
      if (!visible || (enhanced && !revision)) {
        sampler.reset();
      } else {
        sampler.frame(now, frame.presentedFrames, element.getVideoPlaybackQuality?.().droppedVideoFrames ?? 0,
          frame.width, frame.height);
      }
      lastFrame.current = visible ? { width: frame.width, height: frame.height, rtpTimestamp: frame.rtpTimestamp } : null;
      setInputCompatible(frame.rtpTimestamp !== undefined);
      setPresentedRevision(revision);
      callback = element.requestVideoFrameCallback(presented);
    };
    callback = element.requestVideoFrameCallback(presented);
    return () => { stopped = true; clearInterval(report); element.cancelVideoFrameCallback(callback); };
  }, [receiver, session?.id, session?.geometry.revision, session?.workspace?.enhanced,
    session?.workspace?.visible, choice?.epoch, hidden, ended, epoch, waiting]);
  useEffect(() => {
    if (!session) return;
    setPresentedRevision(lastFrame.current && frameMatchesGeometry(session.geometry, lastFrame.current)
      ? session.geometry.revision : 0);
  }, [session?.geometry.revision, session?.geometry.rtp_timestamp, session?.geometry.width, session?.geometry.height]);
  useEffect(() => {
    // Native RTC failures are already routed from the receiver to the agent.
    if (native && nativeStatus?.error && !waiting && !ended) failed(epoch);
  }, [native, nativeStatus?.error, waiting, ended, epoch, failed]);
  useEffect(() => {
    // Count only a continuous visible wait for this receiver's first picture.
    if (!receiver || waiting || hidden || session?.workspace?.visible === false || ended || error || (native ? showing : started)) return;
    const deadline = setTimeout(() => failed(epoch), 30_000);
    return () => clearTimeout(deadline);
  }, [receiver, hidden, session?.workspace?.visible, ended, error, native, showing, started, waiting, epoch, failed]);
  useEffect(() => {
    if (receiver !== 'page' || !session?.offer_sdp || ended || error || waiting || mediaEpoch.current !== epoch) return;
    const controller = new AbortController();
    page.current = controller;
    const element = video.current;
    const fatal = () => { if (!controller.signal.aborted) failed(epoch); };
    const disconnected = () => {
      if (controller.signal.aborted) return;
      if (!epoch) return fatal();
      controller.abort();
      setPlaying(false);
      setInterrupted(true);
      void viewer.interrupted(epoch).catch(() => failed(epoch));
    };
    void receiveWindow(session.offer_sdp, controller.signal, stream => {
      if (!element || controller.signal.aborted) return;
      element.srcObject = stream;
      void element.play().catch(fatal);
    }, disconnected, sdp => epoch ? viewer.answer(sdp, epoch) : viewer.answer(sdp)).catch(fatal);
    return () => {
      controller.abort();
      if (page.current === controller) page.current = null;
      if (element) element.srcObject = null;
    };
  }, [receiver, session?.id, session?.offer_sdp, ended, error, waiting, epoch, failed]);

  useEffect(() => {
    const observer = new ResizeObserver(publishBounds);
    if (video.current) observer.observe(video.current);
    if (stage.current) observer.observe(stage.current);
    if (toolbar.current) observer.observe(toolbar.current);
    window.addEventListener('resize', publishBounds);
    const visibility = () => {
      setHidden(document.hidden);
      if (document.hidden) {
        lastFrame.current = null;
        setPresentedRevision(0);
        setRate(null);
      }
      publishBounds();
    };
    document.addEventListener('visibilitychange', visibility);
    return () => {
      observer.disconnect();
      window.removeEventListener('resize', publishBounds);
      document.removeEventListener('visibilitychange', visibility);
    };
  }, [publishBounds, epoch]);
  useEffect(publishBounds, [session, showing, error, shownRevision, choice, native, fullscreen, overlay, publishBounds]);

  // A Mac of the first release shares one window and keeps its own size.
  const display = session?.display ?? false;
  const status = error ?? (session?.state === 'failed' ? tr('窗口连接已中断')
    : session?.state === 'closed' ? (display ? tr('扩展屏已结束') : tr('窗口共享已结束'))
    : !reconnecting && !showing && (epoch <= 1 || restoredEpoch !== epoch)
      ? (display ? tr('正在连接扩展屏…') : tr('正在连接共享窗口…')) : null);
  const name = session ? (display ? tr('{0} 的扩展屏', session.source_window.app_name) : session.source_window.app_name) : 'Oink-H';
  const geometry = display && session && !ended && showing && shownRevision === session.geometry.revision
    ? session.geometry : null;
  return <OinkProvider defaultTheme="dark" defaultAccent={DEFAULT_ACCENT.value} locale={language === 'zh-Hans' ? 'zh-CN' : 'en-US'}><main className="window-viewer" data-fullscreen={fullscreen}>
    <div className="window-viewer__stage" ref={stage}>
      <video key={epoch} ref={video} autoPlay muted playsInline disablePictureInPicture
        aria-label={display ? name : session?.source_window.title || tr('共享窗口')}
        onPlaying={() => { if (mediaEpoch.current === epoch) { setStarted(true); setPlaying(true); } }}
        onWaiting={() => { if (mediaEpoch.current === epoch) setPlaying(false); }}
        onResize={publishBounds} onLoadedMetadata={publishBounds}
        onContextMenu={event => event.preventDefault()} />
      {reconnecting && <RecoveryStatus waitingForPicture={!waiting && session?.state === 'ready'}/>}
      {status && <div className="window-viewer__status">
        <strong>Oink-H</strong>
        <div role={error || session?.state === 'failed' ? 'alert' : 'status'}>
          <p>{status}</p>
          {session?.error && <p className="window-viewer__detail">{shareErrorText(session.error)}</p>}
        </div>
      </div>}
    </div>
    <footer ref={toolbar} {...focusProps} className="window-viewer__toolbar" hidden={fullscreen && !overlay}>
      <ViewerControls name={name} title={display ? name : session?.source_window.title}
        session={session} reconnecting={reconnecting} toolbarVisible={!hidden && (!fullscreen || overlay)}
        geometry={geometry} fps={rate && rate.revision === geometry?.revision ? rate.fps : null}
        display={display} ended={ended} fullscreen={fullscreen} inputCompatible={inputCompatible} switchFailed={switchFailed}
        transport={choice?.value ?? 'fixed_1200p'} choose={value => {
          if (!session || ended || reconnecting || !choice) return;
          remember(session.peer, value);
          setChoice(current => current && { ...current, value });
        }}
        switchDesktop={switchToWindows} toggleFullscreen={() => changeFullscreen(!fullscreen)}
        pinned={pinned} pinBusy={pinBusy} pinFailed={pinFailed} togglePin={togglePin}
        stop={() => {
          if (closing.current) return;
          closing.current = true;
          retire();
          void viewer.stop().catch(() => { void shell.close(); });
        }} />
    </footer>
  </main></OinkProvider>;
}

function useToolbar(fullscreen: boolean, native: boolean, pinned: boolean, changeFullscreen: (next: boolean) => void) {
  const toolbar = useRef<HTMLElement>(null);
  const [controls, setControls] = useState(false);
  const [focused, setFocused] = useState(false);
  const focusRequested = useRef(false);
  const overlay = fullscreen && (controls || focused || pinned);
  useEffect(() => {
    if (overlay && focusRequested.current) {
      focusRequested.current = false;
      toolbar.current?.querySelector<HTMLElement>('select:enabled, button:enabled')?.focus();
    }
  }, [overlay]);
  useEffect(() => {
    if (!fullscreen) {
      setFocused(false);
      setControls(false);
      return;
    }
    const onKey = (event: KeyboardEvent) => {
      if (event.key === 'Escape' && !event.repeat) {
        if (event.target instanceof HTMLSelectElement) {
          event.target.blur();
          setControls(false);
        } else changeFullscreen(false);
      }
      if (event.key === 'Tab' && toolbar.current?.hidden && !event.altKey && !event.ctrlKey && !event.metaKey) {
        event.preventDefault();
        focusRequested.current = true;
        setControls(true);
      }
    };
    const onPointer = (event: PointerEvent) => {
      if (event.buttons) return;
      const bottom = window.innerHeight - event.clientY;
      if (bottom >= 0 && bottom <= 24) setControls(true);
      else if (!toolbar.current?.hidden && (bottom < 0 || bottom > Math.max(44, toolbar.current?.offsetHeight ?? 0) + 8)) {
        setControls(false);
      }
    };
    window.addEventListener('keydown', onKey);
    // A native picture covers WebView2, including the edge trigger.
    if (!native) window.addEventListener('pointermove', onPointer);
    return () => {
      window.removeEventListener('keydown', onKey);
      window.removeEventListener('pointermove', onPointer);
    };
  }, [fullscreen, native, changeFullscreen]);
  const focusProps = {
    onFocus: (event: React.FocusEvent<HTMLElement>) => {
      if (fullscreen) setFocused(event.target.matches('select, :focus-visible'));
    },
    onBlur: () => setFocused(false),
  };
  return { toolbar, overlay, setControls, focusProps };
}

interface ControlProps {
  session: WindowSession | null;
  toolbarVisible: boolean;
  preview?: boolean;
  name: string;
  title?: string;
  geometry: { width: number; height: number } | null;
  fps: number | null;
  display: boolean;
  ended: boolean;
  reconnecting: boolean;
  fullscreen: boolean;
  pinned: boolean;
  pinBusy?: boolean;
  pinFailed?: boolean;
  togglePin: () => void;
  inputCompatible: boolean;
  switchFailed: boolean;
  transport: ViewerTransport;
  choose: (value: ViewerTransport) => void;
  switchDesktop: () => void;
  toggleFullscreen: () => void;
  stop: () => void;
}

function ViewerControls({ session, toolbarVisible, preview, name, title, geometry, fps, display, ended, fullscreen, inputCompatible,
  switchFailed, transport, choose, switchDesktop, toggleFullscreen, pinned, pinBusy, pinFailed, togglePin,
  stop, reconnecting }: ControlProps) {
  const stopLabel = ended ? tr('关闭') : display ? tr('停止扩展屏') : tr('停止共享窗口');
  const fullLabel = fullscreen ? tr('退出全屏') : tr('全屏');
  const pointerSelection = useRef(false);
  const options = display ? resolutionOptions(!!session?.workspace?.enhanced) : [];
  return <>
    <span className="window-viewer__source" title={title}>
      <bdi>{name}</bdi>
      {geometry && <span className="window-viewer__size">
        <span>{geometry.width} × {geometry.height}</span>{fps !== null && <span>{fps} fps</span>}
      </span>}
    </span>
    {!inputCompatible && !reconnecting && <span role="status">{tr('请更新系统浏览器组件以启用窗口控制')}</span>}
    {switchFailed && <span role="alert">{tr('操作失败')}</span>}
    {pinFailed && !ended && !reconnecting && <span role="alert">{tr('置顶设置失败，请重试')}</span>}
    {toolbarVisible && session && !reconnecting && <DisplayMonitor session={session} viewer preview={preview} />}
    <span className="window-viewer__actions">
      {display && <select aria-label={tr('传输分辨率')} disabled={ended || reconnecting} value={transport}
        title={options.find(option => option.value === transport)?.label}
        onPointerDown={() => { pointerSelection.current = true; }}
        onKeyDown={() => { pointerSelection.current = false; }}
        onChange={event => {
          const selected = options.find(option => option.value === event.currentTarget.value);
          if (selected) choose(selected.value);
          if (pointerSelection.current) event.currentTarget.blur();
        }}>
        {options.map(option => <option key={option.value} value={option.value}>{option.label}</option>)}
      </select>}
      {!ended && <Button size="sm" className="window-viewer__windows" onClick={switchDesktop}
        aria-keyshortcuts="F8" aria-label={tr('切回 Windows')} title={`${tr('切回 Windows')} (F8)`}>
        <svg viewBox="0 0 16 16" aria-hidden><path d="M1 2h6v5H1zm8 0h6v5H9zM1 9h6v5H1zm8 0h6v5H9z"/></svg>
        <span className="window-viewer__switch">{tr('切回 Windows')}</span><kbd aria-hidden>F8</kbd>
      </Button>}
      {display && !ended && !fullscreen && <button type="button" className="window-viewer__pin ok-focusable"
        aria-label={tr('窗口置顶')} aria-pressed={pinned} aria-busy={pinBusy || undefined}
        disabled={pinBusy || reconnecting || session?.state !== 'ready'} onClick={togglePin}
        title={pinned ? tr('取消窗口置顶') : tr('置顶窗口，全屏时自动取消')}>
        <svg viewBox="0 0 16 16" aria-hidden>
          <path d="M5 2h6L10 4v3l2.5 2.5v1H3.5v-1L6 7V4L5 2Z"/><path d="M8 10.5V15"/>
        </svg>
      </button>}
      {(!ended || fullscreen) && <Button size="sm" disabled={pinBusy} onClick={toggleFullscreen} aria-label={fullLabel}
        title={fullscreen ? fullLabel : tr('全屏时，将鼠标移到底部以显示控制栏')}>
        <svg className="window-viewer__compact" viewBox="0 0 16 16" aria-hidden>
          <path d={fullscreen ? 'M5 1v4H1m10-4v4h4M5 15v-4H1m10 4v-4h4' : 'M2 6V2h4m4 0h4v4M2 10v4h4m4 0h4v-4'}/>
        </svg><span className="window-viewer__label">{fullLabel}</span>
      </Button>}
      <Button size="sm" className="window-viewer__stop" data-reconnecting={reconnecting ? '' : undefined}
        aria-label={stopLabel} title={stopLabel} onClick={stop}>
        <svg className="window-viewer__compact" viewBox="0 0 16 16" aria-hidden>
          {ended ? <path d="M3 3l10 10M3 13 13 3"/> : <rect x="3" y="3" width="10" height="10" rx="2"/>}
        </svg><span className="window-viewer__label">{stopLabel}</span>
      </Button>
    </span>
  </>;
}

/** Browser-only QA: exercise the production controls without opening a receiver or calling IPC. */
export function ViewerPreview() {
  const language = useLanguage();
  const [transport, setTransport] = useState<ViewerTransport>('fixed_1800p');
  const [fullscreen, setFullscreen] = useState(false);
  const [pinned, setPinned] = useState(false);
  const [windows, setWindows] = useState(false);
  const [ended, setEnded] = useState(false);
  const params = new URLSearchParams(location.search);
  const waitingForPicture = params.get('state') === 'picture';
  const reconnecting = !ended && (params.get('state') === 'reconnecting' || waitingForPicture);
  const capture = params.get('capture');
  const fast = adaptiveResolution(transport);
  const { toolbar, overlay, focusProps } = useToolbar(fullscreen, false, ended || reconnecting, setFullscreen);
  useEffect(() => { document.documentElement.dataset.view = 'viewer'; }, []);
  const name = tr('{0} 的扩展屏', 'MacBook Pro');
  const { width, height } = transport === 'follow'
    ? { width: window.innerWidth, height: window.innerHeight - (fullscreen ? 0 : 44) } : fixedResolutions[transport];
  const rect = { x: 0, y: 0, width, height };
  const session: WindowSession = {
    id: 'viewer-preview', peer: 'preview-mac', direction: 'viewer', display: true,
    state: ended ? 'closed' : reconnecting && !waitingForPicture ? 'reconnecting' : 'ready', error: null, offer_sdp: null,
    source_window: { id: 1, pid: 1, app_name: 'MacBook Pro', title: name, rect },
    geometry: { revision: 1, width, height, rect, rtp_timestamp: 1 },
    workspace: { enhanced: true, transport_epoch: reconnecting ? 2 : 1, visible: !windows, resolution: transport, docked_to: null },
  };
  return <OinkProvider defaultTheme="dark" defaultAccent={DEFAULT_ACCENT.value} locale={language === 'zh-Hans' ? 'zh-CN' : 'en-US'}>
    <main className="window-viewer" data-fullscreen={fullscreen}>
      <div className="window-viewer__stage">
        {windows && <div className="window-viewer__status"><Button onClick={() => setWindows(false)}>{tr('返回扩展屏')}</Button></div>}
        {ended && <div className="window-viewer__status">{tr('扩展屏已结束')}</div>}
        {reconnecting && !windows && <RecoveryStatus waitingForPicture={waitingForPicture}/>}
      </div>
      <footer ref={toolbar} {...focusProps} className="window-viewer__toolbar" hidden={windows || (fullscreen && !overlay)}>
        <ViewerControls name={name} title={name} geometry={ended || reconnecting ? null : session.geometry} reconnecting={reconnecting}
          session={session} toolbarVisible={!windows && (!fullscreen || overlay)} preview
          fps={capture === 'idle' ? 4 : fast ? (capture === 'slow' ? 40 : 59) : 30}
          display ended={ended} fullscreen={fullscreen} inputCompatible switchFailed={false}
          transport={transport} choose={setTransport} switchDesktop={() => setWindows(true)}
          pinned={pinned} togglePin={() => setPinned(!pinned)}
          toggleFullscreen={() => { setPinned(false); setFullscreen(!fullscreen); }} stop={() => setEnded(!ended)} />
      </footer>
    </main>
  </OinkProvider>;
}
