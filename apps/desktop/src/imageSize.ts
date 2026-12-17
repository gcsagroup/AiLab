import type { Runtime } from './types';

export const DEFAULT_IMAGE_SIZE = { width: 1024, height: 1024 };
export const IMAGE_MIN = 64;
export const IMAGE_MAX = 4096;
export const ratios = ['1:1', '3:2', '4:3', '16:9', '21:9'] as const;
export type ImageRatio = typeof ratios[number];

export function imageSize(runtime: Runtime) {
  return {
    width: runtime.width ?? runtime.size ?? DEFAULT_IMAGE_SIZE.width,
    height: runtime.height ?? runtime.size ?? DEFAULT_IMAGE_SIZE.height,
  };
}

export function validDimension(n: number) {
  return Number.isInteger(n) && n >= IMAGE_MIN && n <= IMAGE_MAX;
}

export function imageHeight(width: number, ratio: ImageRatio) {
  const [x, y] = ratio.split(':').map(Number);
  return Math.round(width * y / x);
}

export function matchingRatio(width: number, height: number) {
  if (!validDimension(width) || !validDimension(height)) return 'custom';
  return ratios.find(r => imageHeight(width, r) === height) ?? 'custom';
}

export function reducedRatio(width: number, height: number) {
  let x = width, y = height;
  while (y) [x, y] = [y, x % y];
  return (width / x) + ':' + (height / x);
}
