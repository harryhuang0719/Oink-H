export interface Receiver {
  close(): void;
}

/** One native viewer owns one receiver; signaling stays on Oink-H's paired link. */
export async function receiveWindow(
  offer: string,
  signal: AbortSignal,
  onStream: (stream: MediaStream) => void,
  onFailure: (error: Error) => void,
  answer: (sdp: string) => Promise<void>,
): Promise<Receiver> {
  const peer = new RTCPeerConnection({ iceServers: [] });
  let closed = false;
  let video: MediaStreamTrack | undefined;
  const close = () => {
    if (closed) return;
    closed = true;
    signal.removeEventListener('abort', close);
    peer.ontrack = null;
    peer.onconnectionstatechange = null;
    if (video) {
      video.onended = null;
      video.stop();
    }
    peer.close();
  };
  const lost = () => {
    if (closed) return;
    close();
    onFailure(new Error('connection_failed'));
  };
  if (signal.aborted) { close(); throw new DOMException('Cancelled', 'AbortError'); }
  signal.addEventListener('abort', close, { once: true });
  peer.ontrack = event => {
    if (closed || event.track.kind !== 'video') return;
    if (video && video !== event.track) {
      video.onended = null;
      video.stop();
    }
    const track = event.track;
    video = track;
    track.onended = () => { if (video === track) lost(); };
    onStream(event.streams[0] ?? new MediaStream([event.track]));
  };
  peer.onconnectionstatechange = () => {
    if (peer.connectionState === 'failed' || peer.connectionState === 'closed') lost();
  };
  try {
    await peer.setRemoteDescription({ type: 'offer', sdp: offer });
    if (closed) throw new DOMException('Cancelled', 'AbortError');
    const local = await peer.createAnswer();
    if (closed) throw new DOMException('Cancelled', 'AbortError');
    await peer.setLocalDescription(local);
    if (closed) throw new DOMException('Cancelled', 'AbortError');
    await completeIce(peer, signal);
    if (closed) throw new DOMException('Cancelled', 'AbortError');
    const sdp = peer.localDescription?.sdp;
    if (!sdp || new TextEncoder().encode(sdp).byteLength > 8192) throw new Error('answer_too_large');
    await answer(sdp);
    if (closed) throw new DOMException('Cancelled', 'AbortError');
    return { close };
  } catch (error) {
    close();
    throw error;
  }
}

function completeIce(peer: RTCPeerConnection, signal: AbortSignal): Promise<void> {
  if (peer.iceGatheringState === 'complete') return Promise.resolve();
  return new Promise((resolve, reject) => {
    const finish = (error?: Error) => {
      clearTimeout(timeout);
      peer.removeEventListener('icegatheringstatechange', changed);
      signal.removeEventListener('abort', aborted);
      if (error) reject(error); else resolve();
    };
    const changed = () => { if (peer.iceGatheringState === 'complete') finish(); };
    const aborted = () => finish(new DOMException('Cancelled', 'AbortError'));
    const timeout = setTimeout(() => finish(new Error('ice_timeout')), 15_000);
    peer.addEventListener('icegatheringstatechange', changed);
    signal.addEventListener('abort', aborted, { once: true });
    if (signal.aborted) aborted(); else changed();
  });
}
