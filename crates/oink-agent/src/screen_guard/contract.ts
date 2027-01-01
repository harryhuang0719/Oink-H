export type GuardAction = { kind: 'list' } | { kind: 'save' | 'keep' | 'restore'; revision: string };

export type GuardScreen = {
  id: string; // opaque, stable within this owner; never a device path
  name: string;
  primary: boolean;
  x: number;
  y: number;
  width: number;
  height: number;
  pixel_width: number;
  pixel_height: number;
  rotation: 0 | 90 | 180 | 270;
  refresh_millihz: number; // 0 if not reported
};

export type GuardSnapshot = {
  revision: string;
  current: GuardScreen[];
  saved: GuardScreen[];
  source: 'confirmed' | 'before_extension' | null;
  drift: 'none' | 'changed' | 'during_extension' | 'hardware';
  can_save: boolean; // first baseline, or explicitly confirm the automatic baseline
  can_keep: boolean; // intentionally replace the baseline with this changed setup
  can_restore: boolean; // ask for explicit confirmation of the displayed diff
  problem: 'paused' | 'unavailable' | 'storage' | 'invalid_snapshot' | 'permission' | 'unsupported' | 'hardware' | 'stale' | 'failed' | 'rollback_failed' | null;
};
