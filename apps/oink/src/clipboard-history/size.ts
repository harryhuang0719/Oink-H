import { formatFixed } from '../i18n';

export function size(bytes: number) {
  if (bytes < 1000) return `${bytes} B`;
  if (bytes < 1_000_000) return `${formatFixed(bytes / 1000, 1)} KB`;
  if (bytes < 1_000_000_000) return `${formatFixed(bytes / 1_000_000, 1)} MB`;
  return `${formatFixed(bytes / 1_000_000_000, 1)} GB`;
}
