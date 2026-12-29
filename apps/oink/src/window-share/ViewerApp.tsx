import { useCallback, useEffect, useRef, useState } from 'react';
import { Button, OinkProvider } from 'oink-ui';
import { getCurrentWebviewWindow } from '@tauri-apps/api/webviewWindow';
import { setLanguage, tr, useLanguage } from '../i18n';
import { DEFAULT_ACCENT } from '../settings/appearance';
import { shell } from '../api/client';
import { revealWhenReady } from '../window/ready';
import { viewer, type ResolutionRequest } from './api';
import { shareErrorText } from './errors';
import { fixedResolutions, resolutionOptions } from './extendScreen';
import { DisplayMonitor } from './DisplayMonitor';
import { PLAYBACK_WINDOW_MS, PRESENTED_WINDOW_MS, presentedSampler } from './presented';
import { receiveWindow } from './receiver';
import {
  frameMatchesGeometry, newerNativeStatus, pictureRect,
  type NativeStatus, type ViewerTransport, type WindowSession,
} from './types';
import './window-share.css';

function retainInitialOffer(previous: WindowSession | null, next: WindowSession): WindowSession {
  if (previous && (next.id !== previous.id || next.peer !== previous.peer || next.direction !== previous.direction
    || previous.state === 'closed' || previous.state === 'failed'
    || (previous.state === 'ready' && next.state === 'connecting')
    || (next.state === 'ready' && next.geometry.revision < previous.geometry.revision))) return previous;
  if (next.state === 'closed' || next.state === 'failed') return { ...next, offer_sdp: null };
  // The backend clears SDP after accepting the answer; that acknowledgement
  // must not retire the receiver which is still connecting or playing.
  return previous?.id === next.id && previous.offer_sdp
    ? { ...next, offer_sdp: previous.offer_sdp } : next;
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
  const [choice, setChoice] = useState<Choice | null>(null);
  const [rate, setRate] = useState<{ revision: number; fps: number } | null>(null);
  const sequence = useRef(0);
  const [switchFailed, setSwitchFailed] = useState(false);
  // Who receives the stream: unknown until attached, then the window itself
  // (a native picture above this page) or this page's own receiver.
  const [receiver, setReceiver] = useState<'native' | 'page' | null>(null);
  const [nativeStatus, setNativeStatus] = useState<NativeStatus | null>(null);
  const video = useRef<HTMLVideoElement>(null);
  const stage = useRef<HTMLDivElement>(null);
  const changeFullscreen = useCallback((next: boolean) => {
    void viewer.fullscreen(next).then(() => setFullscreen(next)).catch(() => {});
  }, []);
  const { toolbar, overlay, setControls, focusProps } = useToolbar(fullscreen, receiver === 'native',
    session?.state === 'failed' || session?.state === 'closed' || !!error || switchFailed, changeFullscreen);
  const lastFrame = useRef<{ width: number; height: number; rtpTimestamp?: number } | null>(null);
  const native = receiver === 'native';
  // The native picture is the only witness of what it shows.
  const showing = native ? !!nativeStatus?.playing && !nativeStatus.error : playing;
  const shownRevision = native ? nativeStatus?.presented_revision ?? 0 : presentedRevision;
  const ended = session?.state === 'closed' || session?.state === 'failed';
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
      media_ready: ready && !failure && !state.current.overlay && document.visibilityState === 'visible'
        && revision === current.geometry.revision && current.state === 'ready'
        // A native picture reports its revision only for a picture of the geometry's size.
        && (nativePicture || (element.videoWidth === current.geometry.width
          && element.videoHeight === current.geometry.height)),
      stage_width: area.width, stage_height: area.height, transport: selected.value,
      control_epoch: selected.epoch, sequence: ++sequence.current,
    }).catch(() => { /* A closing native window has already released its input. */ });
  }, []);

  useEffect(() => {
    let stopped = false;
    const listeners: (() => void)[] = [];
    let current: WindowSession | null = null;
    let pendingSession: WindowSession | null = null;
    const pending: { request?: ResolutionRequest } = {};
    let epoch = 0;
    const { __OINK_WINDOW_GENERATION__: generation, __OINK_VIEWER_PEER__: peer } = window as Window & {
      __OINK_WINDOW_GENERATION__?: number;
      __OINK_VIEWER_PEER__?: string;
    };
    const stopReveal = revealWhenReady(() => { void shell.ready(); });
    document.documentElement.dataset.view = 'viewer';
    const applyRequest = (request: ResolutionRequest, fromAttach = false) => {
      if (!current?.workspace || !current.display || current.id !== request.session_id
        || current.state === 'closed' || current.state === 'failed' || request.generation !== generation
        || (fromAttach ? request.epoch !== epoch : request.epoch <= epoch)
        || !resolutionOptions().some(option => option.value === request.resolution)) return false;
      epoch = request.epoch;
      remember(current.peer, request.resolution);
      setChoice({ value: request.resolution, epoch });
      return true;
    };
    void (async () => {
      const webview = getCurrentWebviewWindow();
      const listen = async <T,>(name: string, receive: (payload: T) => void) => {
        const off = await webview.listen<T>(name, event => { if (!stopped) receive(event.payload); });
        if (stopped) off();
        else listeners.push(off);
      };
      await Promise.all([
        listen<WindowSession>('viewer-session', next => {
          if (!current) {
            pendingSession = retainInitialOffer(pendingSession, next);
            return;
          }
          current = retainInitialOffer(current, next);
          setSession(current);
        }),
        listen<NativeStatus>('viewer-native', next => setNativeStatus(previous => newerNativeStatus(previous, next))),
        listen<[number, number]>('viewer-rate', ([revision, fps]) => {
          if (current?.geometry.revision === revision) setRate({ revision, fps });
        }),
        listen<boolean>('viewer-toolbar', setControls),
        listen<ResolutionRequest>('viewer-resolution', request => {
          if (current) applyRequest(request);
          else if (request.generation === generation && (!pending.request || request.epoch > pending.request.epoch)) {
            pending.request = request;
          }
        }),
      ]);
      if (stopped) return;
      // Native playback can answer the offer before attach resolves. Hand it
      // this viewer's stored choice now, never a temporary 1200p selection.
      const initialResolution = peer ? savedResolution(peer) : undefined;
      const attached = await viewer.attach(initialResolution);
      if (stopped) return;
      setLanguage(attached.language);
      const snapshot = attached.native;
      if (snapshot) setNativeStatus(previous => newerNativeStatus(previous, snapshot));
      setReceiver(snapshot ? 'native' : 'page');
      current = pendingSession ? retainInitialOffer(attached.session, pendingSession) : attached.session;
      setSession(current);
      // Don't publish a transient default or write an echoed workspace back
      // to storage. A command may have arrived before attach or overtaken it.
      const initial = attached.resolution_request;
      epoch = attached.control_epoch ?? 0;
      if (pending.request && applyRequest(pending.request)) return;
      if (initial && applyRequest(initial, true)) return;
      const saved = current.display ? (current.peer === peer ? initialResolution : savedResolution(current.peer)) : undefined;
      const fallback = current.workspace?.enhanced ? current.workspace.resolution : 'fixed_1200p';
      setChoice({ value: saved ?? fallback, epoch });
    })().catch(() => { if (!stopped) setError(tr('无法打开共享窗口')); });
    return () => { stopped = true; stopReveal(); listeners.forEach(off => off()); };
  }, [setControls]);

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
    if (receiver !== 'page' || !element || !session?.id || ended) return;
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
      if (!current || !choice || document.hidden || current.workspace?.visible === false
        || current.geometry.revision !== session.geometry.revision
        || (enhanced && (current.state !== 'ready' || revision !== current.geometry.revision))) return;
      const rate = sampler.flush(performance.now());
      if (!rate || rate.window_ms < 100) return;
      if (revision) setRate({ revision, fps: Math.round(rate.presented_frames * 1000 / rate.window_ms) });
      void viewer.stats({ ...rate, revision, control_epoch: choice.epoch })
        .catch(() => { /* A closing viewer drops its last window. */ });
    }, enhanced ? PLAYBACK_WINDOW_MS : PRESENTED_WINDOW_MS);
    const presented = (now: number, metadata: VideoFrameCallbackMetadata) => {
      if (stopped) return;
      const current = state.current.session;
      const frame = metadata;
      const revision = current && frameMatchesGeometry(current.geometry, frame) ? current.geometry.revision : 0;
      if (document.hidden || current?.workspace?.visible === false || (enhanced && !revision)) {
        sampler.reset();
      } else {
        sampler.frame(now, frame.presentedFrames, element.getVideoPlaybackQuality?.().droppedVideoFrames ?? 0,
          frame.width, frame.height);
      }
      lastFrame.current = { width: frame.width, height: frame.height, rtpTimestamp: frame.rtpTimestamp };
      setInputCompatible(frame.rtpTimestamp !== undefined);
      setPresentedRevision(revision);
      callback = element.requestVideoFrameCallback(presented);
    };
    callback = element.requestVideoFrameCallback(presented);
    return () => { stopped = true; clearInterval(report); element.cancelVideoFrameCallback(callback); };
  }, [receiver, session?.id, session?.geometry.revision, session?.workspace?.enhanced,
    session?.workspace?.visible, choice?.epoch, hidden, ended]);
  useEffect(() => {
    if (!session) return;
    setPresentedRevision(lastFrame.current && frameMatchesGeometry(session.geometry, lastFrame.current)
      ? session.geometry.revision : 0);
  }, [session?.geometry.revision, session?.geometry.rtp_timestamp, session?.geometry.width, session?.geometry.height]);
  useEffect(() => {
    setError(null);
    setPlaying(false);
  }, [session?.id]);
  useEffect(() => {
    // The native picture ended (decoder, device or connection): so does the session.
    if (!native || !nativeStatus?.error || ended) return;
    setError(tr('窗口连接已中断'));
    void viewer.stop(false).catch(() => {});
  }, [native, nativeStatus?.error, ended]);
  useEffect(() => {
    // A minimized viewer may intentionally receive no video at all. Count
    // only a continuous visible wait for the first picture, never a pause.
    if (!receiver || hidden || session?.workspace?.visible === false || ended || error || (native ? showing : started)) return;
    const deadline = setTimeout(() => {
      setError(tr('窗口连接已中断'));
      void viewer.stop(false).catch(() => {});
    }, 30_000);
    return () => clearTimeout(deadline);
  }, [receiver, hidden, session?.workspace?.visible, ended, error, native, showing, started]);
  useEffect(() => {
    // Not before the window says who receives: a native picture has answered the offer already.
    if (receiver !== 'page' || !session?.offer_sdp || ended || error) return;
    const controller = new AbortController();
    const failed = () => {
      if (controller.signal.aborted) return;
      setPlaying(false);
      setError(tr('窗口连接已中断'));
      void viewer.stop(false).catch(() => {});
      controller.abort();
    };
    setError(null);
    setPlaying(false);
    const element = video.current;
    void receiveWindow(session.offer_sdp, controller.signal, stream => {
      if (!element || controller.signal.aborted) return;
      element.srcObject = stream;
      void element.play().catch(failed);
    }, failed, sdp => viewer.answer(sdp)).catch(error => {
      if (!(error instanceof DOMException && error.name === 'AbortError')) failed();
    });
    return () => {
      controller.abort();
      if (element) element.srcObject = null;
    };
  }, [receiver, session?.id, session?.offer_sdp, ended, error]);

  useEffect(() => {
    const observer = new ResizeObserver(publishBounds);
    if (video.current) observer.observe(video.current);
    if (stage.current) observer.observe(stage.current);
    if (toolbar.current) observer.observe(toolbar.current);
    window.addEventListener('resize', publishBounds);
    const visibility = () => {
      setHidden(document.hidden);
      if (document.hidden) setRate(null);
      publishBounds();
    };
    document.addEventListener('visibilitychange', visibility);
    return () => {
      observer.disconnect();
      window.removeEventListener('resize', publishBounds);
      document.removeEventListener('visibilitychange', visibility);
    };
  }, [publishBounds]);
  useEffect(publishBounds, [session, showing, error, shownRevision, choice, native, fullscreen, overlay, publishBounds]);

  // A Mac of the first release shares one window and keeps its own size.
  const display = session?.display ?? false;
  const status = error ?? (session?.state === 'failed' ? tr('窗口连接已中断')
    : session?.state === 'closed' ? (display ? tr('扩展屏已结束') : tr('窗口共享已结束'))
    : !showing ? (display ? tr('正在连接扩展屏…') : tr('正在连接共享窗口…')) : null);
  const name = session ? (display ? tr('{0} 的扩展屏', session.source_window.app_name) : session.source_window.app_name) : 'Oink-H';
  const geometry = display && session && !ended && showing && shownRevision === session.geometry.revision
    ? session.geometry : null;
  return <OinkProvider defaultTheme="dark" defaultAccent={DEFAULT_ACCENT.value} locale={language === 'zh-Hans' ? 'zh-CN' : 'en-US'}><main className="window-viewer" data-fullscreen={fullscreen}>
    <div className="window-viewer__stage" ref={stage}>
      <video ref={video} autoPlay muted playsInline disablePictureInPicture
        aria-label={display ? name : session?.source_window.title || tr('共享窗口')}
        onPlaying={() => { setStarted(true); setPlaying(true); }} onWaiting={() => setPlaying(false)}
        onResize={publishBounds} onLoadedMetadata={publishBounds}
        onContextMenu={event => event.preventDefault()} />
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
        session={session} toolbarVisible={!hidden && (!fullscreen || overlay)}
        geometry={geometry} fps={rate && rate.revision === geometry?.revision ? rate.fps : null}
        display={display} ended={ended} fullscreen={fullscreen} inputCompatible={inputCompatible} switchFailed={switchFailed}
        transport={choice?.value ?? 'fixed_1200p'} choose={value => {
          if (!session || ended || !choice) return;
          remember(session.peer, value);
          setChoice(current => current && { ...current, value });
        }}
        switchDesktop={switchToWindows} toggleFullscreen={() => changeFullscreen(!fullscreen)}
        stop={() => { void viewer.stop().catch(() => { void shell.close(); }); }} />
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
  fullscreen: boolean;
  inputCompatible: boolean;
  switchFailed: boolean;
  transport: ViewerTransport;
  choose: (value: ViewerTransport) => void;
  switchDesktop: () => void;
  toggleFullscreen: () => void;
  stop: () => void;
}

function ViewerControls({ session, toolbarVisible, preview, name, title, geometry, fps, display, ended, fullscreen, inputCompatible,
  switchFailed, transport, choose, switchDesktop, toggleFullscreen, stop }: ControlProps) {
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
    {!inputCompatible && <span role="status">{tr('请更新系统浏览器组件以启用窗口控制')}</span>}
    {switchFailed && <span role="alert">{tr('操作失败')}</span>}
    {toolbarVisible && session && <DisplayMonitor session={session} viewer preview={preview} />}
    <span className="window-viewer__actions">
      {display && <select aria-label={tr('传输分辨率')} disabled={ended} value={transport}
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
      {(!ended || fullscreen) && <Button size="sm" onClick={toggleFullscreen} aria-label={fullLabel}
        title={fullscreen ? fullLabel : tr('全屏时，将鼠标移到底部以显示控制栏')}>
        <svg className="window-viewer__compact" viewBox="0 0 16 16" aria-hidden>
          <path d={fullscreen ? 'M5 1v4H1m10-4v4h4M5 15v-4H1m10 4v-4h4' : 'M2 6V2h4m4 0h4v4M2 10v4h4m4 0h4v-4'}/>
        </svg><span className="window-viewer__label">{fullLabel}</span>
      </Button>}
      <Button size="sm" className="window-viewer__stop" aria-label={stopLabel} title={stopLabel} onClick={stop}>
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
  const [windows, setWindows] = useState(false);
  const [ended, setEnded] = useState(false);
  const { toolbar, overlay, focusProps } = useToolbar(fullscreen, false, ended, setFullscreen);
  useEffect(() => { document.documentElement.dataset.view = 'viewer'; }, []);
  const name = tr('{0} 的扩展屏', 'MacBook Pro');
  const { width, height } = transport === 'follow'
    ? { width: window.innerWidth, height: window.innerHeight - (fullscreen ? 0 : 44) } : fixedResolutions[transport];
  const rect = { x: 0, y: 0, width, height };
  const session: WindowSession = {
    id: 'viewer-preview', peer: 'preview-mac', direction: 'viewer', display: true,
    state: ended ? 'closed' : 'ready', error: null, offer_sdp: null,
    source_window: { id: 1, pid: 1, app_name: 'MacBook Pro', title: name, rect },
    geometry: { revision: 1, width, height, rect, rtp_timestamp: 1 },
    workspace: { enhanced: true, visible: !windows, resolution: transport, docked_to: null },
  };
  return <OinkProvider defaultTheme="dark" defaultAccent={DEFAULT_ACCENT.value} locale={language === 'zh-Hans' ? 'zh-CN' : 'en-US'}>
    <main className="window-viewer" data-fullscreen={fullscreen}>
      <div className="window-viewer__stage">
        {windows && <div className="window-viewer__status"><Button onClick={() => setWindows(false)}>{tr('返回扩展屏')}</Button></div>}
        {ended && <div className="window-viewer__status">{tr('扩展屏已结束')}</div>}
      </div>
      <footer ref={toolbar} {...focusProps} className="window-viewer__toolbar" hidden={windows || (fullscreen && !overlay)}>
        <ViewerControls name={name} title={name} geometry={ended ? null : session.geometry}
          session={session} toolbarVisible={!windows && (!fullscreen || overlay)} preview
          fps={transport === 'follow' || transport === 'fixed_1800p' ? 59 : 30}
          display ended={ended} fullscreen={fullscreen} inputCompatible switchFailed={false}
          transport={transport} choose={setTransport} switchDesktop={() => setWindows(true)}
          toggleFullscreen={() => setFullscreen(!fullscreen)} stop={() => setEnded(!ended)} />
      </footer>
    </main>
  </OinkProvider>;
}
