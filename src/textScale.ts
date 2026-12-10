import { snapToLevels, stepLevels } from "./levels.ts";

export const TEXT_SCALE_LEVELS = [0.85, 1, 1.1, 1.25, 1.5];
export const DEFAULT_TEXT_SCALE = 1;

export function snapTextScale(value: number): number {
  return snapToLevels(TEXT_SCALE_LEVELS, value, DEFAULT_TEXT_SCALE);
}

export function stepTextScale(current: number, direction: 1 | -1): number {
  return stepLevels(TEXT_SCALE_LEVELS, snapTextScale(current), direction);
}
