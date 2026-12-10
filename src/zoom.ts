import { snapToLevels, stepLevels } from "./levels.ts";

export const ZOOM_LEVELS = [0.67, 0.75, 0.8, 0.9, 1, 1.1, 1.25, 1.5, 1.75, 2];
export const DEFAULT_ZOOM = 1;

export type ZoomShortcut = "in" | "out" | "reset";

export function snapZoom(value: number): number {
  return snapToLevels(ZOOM_LEVELS, value, DEFAULT_ZOOM);
}

export function stepZoom(current: number, direction: 1 | -1): number {
  return stepLevels(ZOOM_LEVELS, snapZoom(current), direction);
}

// Matches the desktop-standard zoom keys, including the shifted (+, _) and
// numpad (+, -, 0) spellings of each shortcut.
export function zoomShortcut(key: string): ZoomShortcut | null {
  if (key === "=" || key === "+") return "in";
  if (key === "-" || key === "_") return "out";
  if (key === "0") return "reset";
  return null;
}
