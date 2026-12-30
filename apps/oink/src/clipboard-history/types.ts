export type HistoryAction =
  | { kind: 'list' }
  | { kind: 'clear' }
  | { kind: 'remove' | 'restore'; id: string };

export interface HistoryEntry {
  id: string;
  at_ms: number;
  from_name: string;
  kind: 'text' | 'image' | 'files';
  preview: string;
  bytes: number;
  available: boolean;
}

export interface HistoryState {
  active: boolean;
  entries: HistoryEntry[];
}

export type TransferAction =
  | { kind: 'list' }
  | { kind: 'fetch' | 'cancel'; id: string }
  | { kind: 'clear_finished' };

export interface TransferEntry {
  id: string;
  from_name: string;
  phase: 'pending' | 'queued' | 'preparing' | 'downloading' | 'reconnecting' | 'ready' | 'failed' | 'cancelled';
  done: number;
  total: number;
  files_done: number;
  files: number;
  files_known: boolean;
  can_fetch: boolean;
  can_cancel: boolean;
}

export interface TransferQueue {
  active: boolean;
  entries: TransferEntry[];
}

export type TransferRequest = (action: TransferAction) => Promise<TransferQueue>;
