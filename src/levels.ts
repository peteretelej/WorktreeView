// One implementation of the level-list snap/step pair shared by the zoom
// and text-scale settings; each domain module keeps its own level set and
// wraps these with its own names.
export function snapToLevels(levels: number[], value: number, fallback: number): number {
  if (!Number.isFinite(value)) return fallback;
  return levels.reduce((best, level) => (Math.abs(level - value) < Math.abs(best - value) ? level : best));
}

export function stepLevels(levels: number[], current: number, direction: 1 | -1): number {
  const index = levels.indexOf(current);
  return levels[Math.min(levels.length - 1, Math.max(0, index + direction))];
}
