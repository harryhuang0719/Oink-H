import { call } from '../api/client';
import { transport } from '../api/transport';
import type { DeviceKey } from '../api/types';
import type { DoctorAction, DoctorSnapshot } from '../../../../crates/oink-agent/src/doctor/contract';
import type { GuardAction, GuardSnapshot } from '../../../../crates/oink-agent/src/screen_guard/contract';

export type DropAction = { kind: 'list' } | { kind: 'clear_finished' }
  | { kind: 'send'; selection: string; peer: DeviceKey }
  | { kind: 'dismiss'; selection: string }
  | { kind: 'accept' | 'decline' | 'cancel' | 'reveal'; id: string }
  | { kind: 'probe'; peer: DeviceKey };
export type DropPeer = { device: DeviceKey; name: string; supported: boolean; online: boolean };
export type DropSelection = { id: string; names: string[] };
export type DropEntry = DropSelection & {
  peer: DeviceKey;
  peer_name: string;
  direction: 'incoming' | 'outgoing';
  phase: 'preparing' | 'waiting' | 'transferring' | 'reconnecting' | 'ready' | 'declined' | 'failed' | 'cancelled';
  done: number;
  total: number;
  files: number;
  folders: number;
  probe: boolean;
  problem: string | null;
};
export type DropSnapshot = {
  active: boolean;
  can_send: boolean;
  can_receive: boolean;
  peers: DropPeer[];
  selections: DropSelection[];
  entries: DropEntry[];
};
export interface ToolsApi {
  drop: (action: DropAction) => Promise<DropSnapshot>;
  pick: (folders: boolean) => Promise<boolean>;
  doctor: (action: DoctorAction) => Promise<DoctorSnapshot>;
  guard: (action: GuardAction) => Promise<GuardSnapshot>;
}

export const nativeTools: ToolsApi = {
  drop: action => call<DropSnapshot>('oink_drop', { action }),
  pick: folders => transport.shell<boolean>('pick_drop_files', { folders }),
  doctor: action => call<DoctorSnapshot>('oink_doctor', { action }),
  guard: action => call<GuardSnapshot>('screen_guard', { action }),
};
