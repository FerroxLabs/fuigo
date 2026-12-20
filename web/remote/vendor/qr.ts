// ISO/IEC 18004 Model 2. Tables are indexed by format level (M, L, H, Q).
const parity = [
  [10,16,26,18,24,16,18,22,22,26,30,22,22,24,24,28,28,26,26,26,26,28,28,28,28,28,28,28,28,28,28,28,28,28,28,28,28,28,28,28],
  [7,10,15,20,26,18,20,24,30,18,20,24,26,30,22,24,28,30,28,28,28,28,30,30,26,28,30,30,30,30,30,30,30,30,30,30,30,30,30,30],
  [17,28,22,16,22,28,26,26,24,28,24,28,22,24,24,30,28,28,26,28,30,24,30,30,30,30,30,30,30,30,30,30,30,30,30,30,30,30,30,30],
  [13,22,18,26,18,24,18,22,20,24,28,26,24,20,30,24,28,28,26,30,28,30,30,30,30,28,30,30,30,30,30,30,30,30,30,30,30,30,30,30]
];
const blocks = [
  [1,1,1,2,2,4,4,4,5,5,5,8,9,9,10,10,11,13,14,16,17,17,18,20,21,23,25,26,28,29,31,33,35,37,38,40,43,45,47,49],
  [1,1,1,1,1,2,2,2,2,4,4,4,4,4,6,6,6,6,7,8,8,9,9,10,12,12,12,13,14,15,16,17,18,19,19,20,21,22,24,25],
  [1,1,2,4,4,4,5,6,8,8,11,11,16,16,18,16,19,21,25,25,25,34,30,32,35,37,40,42,45,48,51,54,57,60,63,66,70,74,77,81],
  [1,1,2,2,4,4,6,6,8,8,8,10,12,16,12,17,16,18,21,20,23,23,25,27,29,34,34,35,38,40,43,45,48,51,53,56,59,62,65,68]
];
type Point = {x: number; y: number; unit: number; hits: number};
type Pixel = (x: number, y: number) => number;
const distance = (a: Point, b: Point) => Math.hypot(a.x - b.x, a.y - b.y);
function runs(line: (index: number) => number, length: number, found: (i: number, unit: number) => void) {
  const count = [0,0,0,0,0];
  let color = 0;
  for (let i = 0; i <= length; i++) {
    const next = i < length ? line(i) : 0;
    if (next === color) { count[4]++; continue; }
    if (color && count[0]) {
      const unit = count.reduce((a, b) => a + b, 0) / 7;
      if (unit >= 1 && count.every((n, k) => Math.abs(n - (k === 2 ? 3 : 1) * unit) < unit * (k === 2 ? 1.25 : .69))) {
        found(i - count[4] - count[3] - count[2] / 2, unit);
      }
    }
    count.shift();
    count.push(1);
    color = next;
  }
}
function finders(pixel: Pixel, width: number, height: number) {
  const points: Point[] = [];
  for (let y = 0; y < height; y += 2) runs(x => pixel(x, y), width, (x, unit) => {
    const margin = Math.ceil(5 * unit), start = Math.max(0, y - margin);
    runs(i => pixel(x, start + i), Math.min(height - start, 2 * margin + 1), (mid, vertical) => {
      const cy = start + mid;
      if (Math.abs(cy - y) > 1.5 * unit || Math.abs(unit - vertical) > .75 * unit) return;
      const average = (unit + vertical) / 2;
      const point = points.find(p => Math.hypot(p.x - x, p.y - cy) < average * 2);
      if (point) {
        const n = ++point.hits;
        point.x += (x - point.x) / n;
        point.y += (cy - point.y) / n;
        point.unit += (average - point.unit) / n;
      } else if (points.length < 80) points.push({x, y: cy, unit: average, hits: 1});
    });
  });
  return points.filter(p => p.hits >= 2).sort((a, b) => b.hits - a.hits).slice(0, 9);
}
const power: number[] = [], logs: number[] = [];
for (let i = 0, x = 1; i < 255; i++) {
  power[i] = x; logs[x] = i; x <<= 1; if (x & 256) x ^= 285;
}
const mult = (a: number, b: number) => a && b ? power[(logs[a] + logs[b]) % 255] : 0;
const divide = (a: number, b: number) => a ? power[(255 + logs[a] - logs[b]) % 255] : 0;
const evaluate = (poly: number[], x: number) => poly.reduceRight((sum, a) => mult(sum, x) ^ a, 0);
function correct(bytes: number[], ecc: number) {
  const syndrome = Array.from({length: ecc}, (_, i) => evaluate([...bytes].reverse(), power[i]));
  if (syndrome.every(n => n === 0)) return true;
  let locator = [1], last = [1], length = 0, delta = 1, shift = 1;
  for (let i = 0; i < ecc; i++) {
    let residual = syndrome[i];
    for (let j = 1; j <= length; j++) residual ^= mult(locator[j] || 0, syndrome[i - j]);
    if (!residual) { shift++; continue; }
    const previous = locator.slice();
    const scale = divide(residual, delta);
    for (let j = 0; j < last.length; j++) locator[j + shift] = (locator[j + shift] || 0) ^ mult(scale, last[j]);
    if (2 * length <= i) {
      length = i + 1 - length; last = previous; delta = residual; shift = 1;
    } else shift++;
  }
  if (2 * length > ecc) return false;
  const errors = bytes.map((_, i) => bytes.length - 1 - i)
    .filter(i => evaluate(locator, power[(255 - i) % 255]) === 0);
  if (errors.length !== length) return false;
  const rows = errors.map((_, i) => [...errors.map(j => power[i * j % 255]), syndrome[i]]);
  for (let i = 0; i < length; i++) {
    const index = rows.findIndex((row, j) => j >= i && row[i]);
    if (index < 0) return false;
    [rows[index], rows[i]] = [rows[i], rows[index]];
    const pivot = rows[i][i];
    rows[i] = rows[i].map(n => divide(n, pivot));
    for (let j = 0; j < length; j++) if (i !== j) {
      const factor = rows[j][i];
      rows[j] = rows[j].map((n, k) => n ^ mult(factor, rows[i][k]));
    }
  }
  errors.forEach((location, i) => { bytes[bytes.length - 1 - location] ^= rows[i][length]; });
  const corrected = bytes.slice().reverse();
  return syndrome.every((_, i) => evaluate(corrected, power[i]) === 0);
}

function alignment(v: number, size: number) {
  if (v === 1) return [];
  const count = Math.floor(v / 7) + 2;
  const step = v === 32 ? 26 : 2 * Math.floor((v * 4 + count * 2 + 1) / (count * 2 - 2));
  return [6, ...Array.from({length: count - 1}, (_, i) => size - 7 - (count - 2 - i) * step)];
}
const masks = [
  (x: number, y: number) => (x + y) % 2, (_: number, y: number) => y % 2,
  (x: number) => x % 3, (x: number, y: number) => (x + y) % 3,
  (x: number, y: number) => (Math.floor(x / 3) + Math.floor(y / 2)) % 2,
  (x: number, y: number) => (x * y) % 2 + (x * y) % 3,
  (x: number, y: number) => ((x * y) % 2 + (x * y) % 3) % 2,
  (x: number, y: number) => ((x + y) % 2 + (x * y) % 3) % 2
];

function decode(sample: Pixel, v: number) {
  const size = v * 4 + 17, near = size - 8;
  const format: number[] = [], duplicate: number[] = [];
  for (let i = 0; i < 15; i++) {
    format.push(i < 6 ? sample(8, i) : i < 8 ? sample(8, i + 1) : i === 8 ? sample(7, 8) : sample(14 - i, 8));
    duplicate.push(i < 8 ? sample(size - 1 - i, 8) : sample(8, size - 15 + i));
  }
  let picked = -1, best = 4;
  for (let candidate = 0; candidate < 32; candidate++) {
    let remainder = candidate;
    for (let i = 0; i < 10; i++) remainder = (remainder << 1) ^ ((remainder >> 9) * 0x537);
    const word = ((candidate << 10) | remainder) ^ 0x5412;
    const differences = (bits: number[]) => bits.filter((n, i) => n !== ((word >>> i) & 1)).length;
    const errors = Math.min(differences(format), differences(duplicate));
    if (errors < best) { best = errors; picked = candidate; }
  }
  if (picked < 0) return;
  const sites = alignment(v, size), mask = masks[picked & 7];
  const reserved = (x: number, y: number) => x === 6 || y === 6 || x < 9 && y < 9 ||
    x >= near && y < 9 || x < 9 && y >= near ||
    v >= 7 && (x >= size - 11 && y < 6 || y >= size - 11 && x < 6) ||
    sites.some(a => Math.abs(x - a) <= 2 && sites.some(b => Math.abs(y - b) <= 2 &&
      !(a === 6 && (b === 6 || b === size - 7) || b === 6 && a === size - 7)));
  const bytes = [];
  let value = 0, count = 0;
  for (let column = size - 1, up = true; column > 0; column -= 2, up = !up) {
    if (column === 6) column--;
    for (let i = 0; i < size; i++) for (let x = column; x >= column - 1; x--) {
      const y = up ? size - i - 1 : i;
      if (reserved(x, y)) continue;
      value = (value << 1) | (sample(x, y) ^ Number(mask(x, y) === 0));
      if (++count === 8) { bytes.push(value); value = count = 0; }
    }
  }
  const level = picked >> 3, n = blocks[level][v - 1], ecc = parity[level][v - 1];
  const short = Math.floor(bytes.length / n), remainder = bytes.length % n;
  const groups = Array.from({length: n}, (_, i) => Array<number>(short + Number(i >= n - remainder)));
  let index = 0;
  for (let i = 0; i <= short - ecc; i++) for (const group of groups) if (i < group.length - ecc) group[i] = bytes[index++];
  for (let i = 0; i < ecc; i++) for (const group of groups) group[group.length - ecc + i] = bytes[index++];
  if (index !== bytes.length || !groups.every(group => correct(group, ecc))) return;
  const data = groups.flatMap(group => group.slice(0, -ecc));
  let offset = 0;
  const read = (bits: number) => {
    let result = 0;
    while (bits--) { result = result * 2 + ((data[offset >> 3] >> (7 - offset % 8)) & 1); offset++; }
    return result;
  };
  if (read(4) !== 4) return;
  const length = read(v < 10 ? 8 : 16);
  if (offset + length * 8 > data.length * 8) return;
  const payload = Array.from({length}, () => read(8));
  if (payload.some(byte => byte < 33 || byte > 126) || read(4) !== 0) return;
  return String.fromCharCode(...payload);
}

function sampleQR(pixel: Pixel, a: Point, b: Point, c: Point, version: number) {
  const span = 10 + 4 * version, edge = span - 3;
  const ux = (b.x - a.x) / span, uy = (b.y - a.y) / span;
  const vx = (c.x - a.x) / span, vy = (c.y - a.y) / span;
  const x = a.x + edge * (ux + vx), y = a.y + edge * (uy + vy);
  let u = 0, v = 0;
  if (version > 1) {
    let best = 18, nearest = Infinity, hitX = x, hitY = y;
    for (let dy = -9; dy <= 9; dy++) for (let dx = -9; dx <= 9; dx++) {
      const px = x + (dx * ux + dy * vx) / 2, py = y + (dx * uy + dy * vy) / 2;
      let score = 0;
      for (let j = -2; j <= 2; j++) for (let i = -2; i <= 2; i++) {
        score += Number(pixel(px + i * ux + j * vx, py + i * uy + j * vy) === Number(Math.max(Math.abs(i), Math.abs(j)) !== 1));
      }
      const d = dx * dx + dy * dy;
      if (score > best || score === best && d < nearest) {
        best = score; nearest = d; hitX = px; hitY = py;
      }
    }
    const ax = b.x - a.x, ay = b.y - a.y, bx = c.x - a.x, by = c.y - a.y;
    const det = ax * by - ay * bx;
    const alpha = ((hitX - a.x) * by - (hitY - a.y) * bx) / det;
    const beta = (ax * (hitY - a.y) - ay * (hitX - a.x)) / det;
    const t = edge / span;
    const scale = (1 - 2 * t) / (1 - alpha - beta);
    if (Number.isFinite(scale)) { u = alpha * scale / t - 1; v = beta * scale / t - 1; }
  }
  return decode((i, j) => {
    const s = (i - 3) / span, t = (j - 3) / span;
    const d = 1 + u * s + v * t;
    const p = s * (1 + u) / d, q = t * (1 + v) / d;
    return pixel(a.x + p * (b.x - a.x) + q * (c.x - a.x), a.y + p * (b.y - a.y) + q * (c.y - a.y));
  }, version);
}

export function decodeQR(image: Pick<ImageData, "data" | "width" | "height">) {
  const {data, width, height} = image;
  const gray = new Uint8Array(width * height);
  let sum = 0;
  for (let i = 0, offset = 0; i < gray.length; i++, offset += 4) {
    gray[i] = (data[offset] * 2 + data[offset + 1] * 5 + data[offset + 2]) >> 3;
    sum += gray[i];
  }
  const threshold = Math.min(205, Math.max(60, sum / gray.length * .85));
  const pixel: Pixel = (x, y) => Number(gray[Math.floor(y) * width + Math.floor(x)] < threshold);
  const points = finders(pixel, width, height);
  for (const a of points) for (const b of points) for (const c of points) {
    if (a === b || a === c || b === c) continue;
    const ab = distance(a, b), ac = distance(a, c), bc = distance(b, c);
    const turn = (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x);
    if (Math.abs(turn) < ab * ac * .75 || Math.abs(ab - ac) > Math.max(ab, ac) * .55 || bc < Math.max(ab, ac)) continue;
    const estimate = Math.round(((ab / ((a.unit + b.unit) / 2) + ac / ((a.unit + c.unit) / 2)) / 2 - 10) / 4);
    for (const version of [estimate, estimate - 1, estimate + 1, estimate - 2, estimate + 2]) {
      if (version < 1 || version > 40) continue;
      const decoded = sampleQR(pixel, a, b, c, version);
      if (decoded) return decoded;
    }
  }
}
