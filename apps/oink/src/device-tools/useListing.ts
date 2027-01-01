import { useCallback, useLayoutEffect, useRef, useState } from 'react';
import type { MessageKey } from '../i18n';

export type Listing<T> = {
  value: T | null;
  pending: string | null;
  error: MessageKey | null;
  refresh: (explicit?: boolean) => void;
  retire: (forget: boolean) => void;
  change: (kind: string, perform: (current: () => boolean, changed: () => boolean) => Promise<T | null>, failure: (reason: unknown) => MessageKey) => void;
};

// Coalesce change notifications. A read started before a command can never
// overwrite the reply. A failed command is never replayed, even after a wake.
export function useListing<T>(read: () => Promise<T>): Listing<T> {
  const [value, setValue] = useState<T | null>(null);
  const [pending, setPending] = useState<string | null>(null);
  const [readError, setReadError] = useState(false);
  const [error, setError] = useState<MessageKey | null>(null);
  const state = useRef({ live: false, visit: 0, sequence: 0, reading: false, changing: false, dirty: false });
  const refresh = useCallback((explicit = false) => {
    const s = state.current;
    if (!s.live || document.hidden) return;
    if (explicit) { setValue(null); setError(null); setReadError(false); }
    if (s.reading || s.changing) { s.dirty = true; return; }
    s.reading = true;
    const sequence = ++s.sequence;
    void read().then(result => {
      if (s.sequence !== sequence || s.dirty || document.hidden) return;
      setValue(result);
      setReadError(false);
    }, () => {
      if (s.sequence !== sequence || s.dirty || document.hidden) return;
      setValue(null);
      setReadError(true);
    }).finally(() => {
      if (s.sequence !== sequence) return;
      s.reading = false;
      if (s.dirty) { s.dirty = false; refresh(); }
    });
  }, [read]);
  const retire = useCallback((forget: boolean) => {
    const s = state.current;
    ++s.visit;
    ++s.sequence;
    s.reading = false;
    s.dirty = false;
    if (forget) { setValue(null); setError(null); setReadError(false); }
  }, []);
  useLayoutEffect(() => {
    const s = state.current;
    s.live = true;
    refresh();
    return () => { s.live = false; retire(false); };
  }, [refresh, retire]);

  const change: Listing<T>['change'] = async (kind, perform, failure) => {
    const s = state.current;
    if (s.changing || !s.live || document.hidden || !value) return;
    const visit = s.visit;
    const current = () => s.live && s.visit === visit && !document.hidden;
    ++s.sequence;
    s.reading = false;
    s.changing = true;
    s.dirty = false;
    setPending(kind);
    setError(null);
    try {
      const next = await perform(current, () => s.dirty);
      if (current() && next) setValue(next);
    } catch (reason) {
      if (current()) {
        setValue(null);
        setError(failure(reason));
      }
    } finally {
      s.changing = false;
      if (s.live) {
        setPending(null);
        if (!current() || s.dirty) { s.dirty = false; refresh(); }
      }
    }
  };
  return { value, pending, error: error ?? (readError ? '无法读取状态。请重试，或更新本机的 Oink-H。' : null), refresh, retire, change };
}
