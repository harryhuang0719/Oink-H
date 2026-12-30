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
