// The browser-only sharing fixture and isolated component tests use these
// in-memory examples. No transport, native dialogs, file paths or timers.
import type { DoctorFinding, DoctorSnapshot } from '../../../../crates/oink-agent/src/doctor/contract';
import type { GuardSnapshot, GuardScreen } from '../../../../crates/oink-agent/src/screen_guard/contract';
import type { DropEntry, DropSnapshot, ToolsApi } from './requests';

function sampleLayout(params: URLSearchParams): GuardSnapshot {
  const primary: GuardScreen = { id: 'builtin', name: params.get('platform') === 'win' ? 'Laptop' : 'MacBook Pro', primary: true, x: 0, y: 0,
    width: 1728, height: 1117, pixel_width: 3456, pixel_height: 2234, rotation: 0, refresh_millihz: 120000 };
  const external: GuardScreen = { ...primary, id: 'desk', name: 'Studio Display', primary: false, x: -2560, y: -180,
    width: 2560, height: 1440, pixel_width: 5120, pixel_height: 2880, refresh_millihz: 60000 };
  const baseline = params.has('empty');
  const blocked = params.has('blocked');
  return {
    revision: 'example-A', source: baseline ? null : 'before_extension', drift: baseline ? 'none' : 'during_extension',
    current: [primary, external], saved: baseline ? [] : [primary, { ...external,
      x: 1728, y: 0, rotation: 90, width: 1440, height: 2560, pixel_width: 2880, pixel_height: 5120 }],
    can_save: baseline && !blocked, can_keep: !baseline && !blocked, can_restore: !baseline && !blocked,
    problem: blocked ? 'permission' : null,
  };
}

function sampleHealth(peer: string | null, recent: boolean, params: URLSearchParams): DoctorSnapshot {
  const online = !!peer && peer !== 'away';
  const network: DoctorFinding = online ? {
    stage: 'network', status: 'ok', reasons: [], samples: 25, age_ms: 500,
    metrics: [
      { kind: 'rtt', value: 6, statistic: 'latest', unit: 'ms' }, { kind: 'rtt', value: 14, statistic: 'max', unit: 'ms' },
      { kind: 'loss', value: 0, statistic: 'max', unit: 'percent' },
    ],
  } : { stage: 'network', status: 'unknown', reasons: [], metrics: [], age_ms: null, samples: 0 };
  const stage = (name: DoctorFinding['stage']): DoctorFinding => ({ ...network, stage: name, metrics: [], status: 'insufficient' });
  return {
    peer, online, local_version: '0.9.9-demo', peer_version: online ? '0.9.9-demo' : null,
    direct_recheck: online || null, direct_drop: online ? peer !== 'legacy' : null, path: online ? 'direct' : null,
    bulk_available: online || null, paused: params.has('inactive'), peer_paused: online ? false : null,
    emergency: false, settling: false, secure_input: false, alerts: 0, capture_active: true,
    local_mouse: 'shared', local_keyboard: 'shared', peer_mouse: online ? 'shared' : null, peer_keyboard: online ? 'local' : null,
    sharing: 'active', permissions: [
      { kind: 'local_network', state: params.has('blocked') ? 'Denied' : 'Granted', required: true },
      { kind: 'screen_recording', state: 'Granted', required: true }, { kind: 'accessibility', state: 'Granted', required: true },
    ],
    file_provider: params.get('platform') === 'win' ? 'unsupported' : 'available', login: 'enabled', window_seconds: 30, network,
    recent: recent ? [
      { stage: 'capture', status: 'ok', reasons: [], samples: 24, age_ms: 85, metrics: [{ kind: 'fresh_fps', value: 29.9, statistic: 'min', unit: 'fps' }] },
      { stage: 'encode', status: 'warning', reasons: ['slow_encode'], samples: 18, age_ms: 100, metrics: [{ kind: 'encode', value: 38, statistic: 'max', unit: 'ms' }] },
      stage('send'), stage('receive'), stage('decode'), stage('present'), stage('input_to_present'),
    ] : null,
  };
}

export function sampleTools(params: URLSearchParams, name = 'Windows PC', reveal?: (name: string) => void): ToolsApi {
  const incoming: DropEntry = {
    id: 'offer', direction: 'incoming', peer: 'remote', peer_name: name, phase: 'waiting', names: ['Q4 Review.pdf'],
    done: 0, total: 3600000, files: 1, folders: 0, probe: false, problem: null,
  };
  const queue: DropSnapshot = {
    active: !params.has('inactive'),
    can_send: !params.has('inactive') && !params.has('receive-only'),
    can_receive: !params.has('inactive') && !params.has('send-only'),
    peers: [
      { device: 'remote', name, supported: !params.has('legacy'), online: true },
      { device: 'legacy', name: 'Design workstation', supported: false, online: true },
      { device: 'away', name: 'Notebook', supported: true, online: false },
    ],
    selections: params.has('empty') ? [] : [{ id: 'stage', names: ['Research', 'Budget.xlsx'] }],
    entries: params.has('empty') ? [] : [incoming,
      { ...incoming, id: 'sent', direction: 'outgoing', phase: 'transferring', names: ['Illustrations'], files: 8, folders: 1, done: 1800000 },
      { ...incoming, id: 'ready', phase: 'ready', names: ['Photos.zip'], done: 3600000 },
    ],
  };
  let serial = 0;
  let guard = sampleLayout(params);
  function check() {
    if (params.has('error')) throw new Error('Unavailable');
  }
  return {
    async drop(action) {
      check();
      if (action.kind === 'probe' || action.kind === 'send') {
        if (params.has('blocked')) throw { detail: 'drop_permission' };
        const target = queue.peers.find(peer => peer.device === action.peer);
        if (!target?.supported || !target.online) throw { detail: 'drop_unsupported' };
        const probe = action.kind === 'probe';
        const chosen = probe ? null : queue.selections.find(row => row.id === action.selection);
        queue.entries = [{ ...incoming, peer: target.device, peer_name: target.name, id: `example-${++serial}`, direction: 'outgoing',
          names: chosen?.names ?? [], phase: probe ? 'ready' : 'waiting', files: 2, folders: 1, probe,
          total: probe ? 512 : 1800000, done: probe ? 512 : 0 }, ...queue.entries];
      }
      if ('selection' in action) queue.selections = queue.selections.filter(row => row.id !== action.selection);
      if ('id' in action && action.kind !== 'reveal') queue.entries = queue.entries.map(row => row.id !== action.id ? row : {
        ...row, phase: action.kind === 'accept' ? 'ready' : action.kind === 'decline' ? 'declined' : 'cancelled',
        done: action.kind === 'accept' ? row.total : row.done,
      });
      if (action.kind === 'clear_finished') queue.entries = queue.entries.filter(row => !['ready', 'declined', 'failed', 'cancelled'].includes(row.phase));
      if (action.kind === 'reveal') {
        const item = queue.entries.find(row => row.id === action.id && row.direction === 'incoming' && row.phase === 'ready' && !row.probe);
        if (!item) throw { detail: 'drop_unavailable' };
        reveal?.(item.names.join(', '));
      }
      return { ...queue };
    },
    async pick(folders) {
      if (params.has('cancel')) return false;
      queue.selections = [{ id: `item-${++serial}`, names: [folders ? 'Project notes' : 'Planning.xlsx'] }, ...queue.selections];
      return true;
    },
    async doctor(action) { check(); return sampleHealth(action.peer ?? null, action.kind === 'recent', params); },
    async guard(action) {
      check();
      if (action.kind === 'list') return guard;
      if (action.revision !== guard.revision) return { ...guard, problem: 'stale' };
      const layout = action.kind === 'restore' ? guard.saved : guard.current;
      guard = { ...guard, current: layout, saved: layout, source: 'confirmed', revision: `example-${++serial}`,
        can_save: false, can_keep: false, can_restore: false, drift: 'none' };
      return guard;
    },
  };
}
