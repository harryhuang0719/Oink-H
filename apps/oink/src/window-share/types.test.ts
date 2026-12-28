import { expect, it } from 'vitest';
import { frameMatchesGeometry, pictureRect, type WindowGeometry } from './types';

it('maps only the picture inside horizontal and vertical letterboxing', () => {
  expect(pictureRect({ x: 10, y: 40, width: 800, height: 600 }, 1280, 720))
    .toEqual({ x: 10, y: 115, width: 800, height: 450 });
  expect(pictureRect({ x: 0, y: 0, width: 800, height: 400 }, 400, 400))
    .toEqual({ x: 200, y: 0, width: 400, height: 400 });
});

it('waits for the actual RTP frame belonging to the new geometry, including clock wrap', () => {
  const geometry: WindowGeometry = { revision: 2, rect: { x: 0, y: 0, width: 2000, height: 1125 }, width: 1280, height: 720, rtp_timestamp: 0xfffffff0 };
  expect(frameMatchesGeometry(geometry, { width: 1280, height: 720, rtpTimestamp: 0xffffffe0 })).toBe(false);
  expect(frameMatchesGeometry(geometry, { width: 1280, height: 720, rtpTimestamp: 0xfffffff0 })).toBe(true);
  expect(frameMatchesGeometry(geometry, { width: 1280, height: 720, rtpTimestamp: 20 })).toBe(true);
  expect(frameMatchesGeometry(geometry, { width: 640, height: 360, rtpTimestamp: 20 })).toBe(false);
  expect(frameMatchesGeometry(geometry, { width: 1280, height: 720 })).toBe(false);
  expect(frameMatchesGeometry({ ...geometry, rtp_timestamp: null }, { width: 1280, height: 720, rtpTimestamp: 20 })).toBe(false);
});
it('does not create an input surface before there is valid picture geometry', () => {
  expect(pictureRect({ x: 0, y: 0, width: 0, height: 400 }, 1280, 720)).toBeNull();
  expect(pictureRect({ x: 0, y: 0, width: 800, height: 400 }, NaN, 720)).toBeNull();
});

/** The source router's mapping: a physical pointer inside the picture → normalized u, v. */
function mapClick(picture: { x: number; y: number; width: number; height: number }, px: number, py: number) {
  const inside = px >= picture.x && py >= picture.y && px < picture.x + picture.width && py < picture.y + picture.height;
  return inside ? { u: (px - picture.x) / picture.width, v: (py - picture.y) / picture.height } : null;
}

it('maps a 1200p desktop to the presented pixels at 150% DPI and excludes the toolbar and pillarboxes', () => {
  const stage = { x: 0, y: 0, width: 2560 / 1.5, height: 1600 / 1.5 - 44 };
  const full = pictureRect(stage, 1920, 1200)!;
  const physical = { x: full.x * 1.5, y: full.y * 1.5, width: full.width * 1.5, height: full.height * 1.5 };
  expect(physical.height).toBeCloseTo(1534);
  expect(physical.width).toBeCloseTo(2454.4);
  expect(physical.x).toBeCloseTo(52.8);
  expect(mapClick(physical, 1280, 767)?.u).toBeCloseTo(.5);
  expect(mapClick(physical, 1280, 767)?.v).toBeCloseTo(.5);
  expect(mapClick(physical, 52, 0)).toBeNull();
  expect(mapClick(physical, 2508, 0)).toBeNull();
  expect(mapClick(physical, 1280, 1535)).toBeNull();
  expect(pictureRect({ x: 0, y: 0, width: 800, height: 900 }, 1920, 1200)).toEqual({ x: 0, y: 200, width: 800, height: 500 });
  expect(pictureRect({ x: 0, y: 0, width: 2000, height: 450 }, 1920, 1200)).toEqual({ x: 640, y: 0, width: 720, height: 450 });
});
