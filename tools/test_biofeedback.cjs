// Run without a browser; exercise the actual biofeedback helpers from dashboard/web/app.js.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');

const source = fs.readFileSync('dashboard/web/app.js', 'utf8');
const start = source.indexOf('// ── biofeedback pure helpers (tested by tools/test_biofeedback.cjs) ──');
const end = source.indexOf('// ── end biofeedback pure helpers ──');
assert(start > 0 && end > start, 'biofeedback pure helper markers missing in app.js');

const context = vm.createContext({});
vm.runInContext(source.slice(start, end) + '\nglobalThis.DEFAULT_BREATH_PROTOCOLS = DEFAULT_BREATH_PROTOCOLS;', context);

// 1. Default catalog parity with Rust breath_protocols().
assert.equal(context.DEFAULT_BREATH_PROTOCOLS.length, 5);
const box4 = context.DEFAULT_BREATH_PROTOCOLS.find((p) => p.id === 'box_4');
const sigh = context.DEFAULT_BREATH_PROTOCOLS.find((p) => p.id === 'phys_sigh');
assert(box4 && sigh);

// 2. Pacer phase transitions, cosine midpoint, top-up fullness, and cycle wrapping.
const b0 = context.pacerState(box4, 0);
assert.equal(b0.phase, 'inhale');
assert.equal(b0.cycles, 0);
assert.equal(b0.fullness, 0);

const bMid = context.pacerState(box4, 2);
assert(Math.abs(bMid.fullness - 0.5) < 1e-12, `expected 0.5, got ${bMid.fullness}`);
assert(Math.abs(bMid.phaseRemainingS - 2) < 1e-12);

assert.equal(context.pacerState(box4, 5).phase, 'hold_in');
assert.equal(context.pacerState(box4, 5).fullness, 1);
assert.equal(context.pacerState(box4, 9).phase, 'exhale');
assert.equal(context.pacerState(box4, 13).phase, 'hold_out');
assert.equal(context.pacerState(box4, 17).cycles, 1);

const sTop = context.pacerState(sigh, 2.0);
assert.equal(sTop.phase, 'top_up');
assert(Math.abs(sTop.fullness - 0.8) < 1e-9, `expected 0.8 at top-up start, got ${sTop.fullness}`);
assert.equal(context.pacerState(sigh, 2.5).phase, 'top_up');
assert(context.pacerState(sigh, 2.5).fullness > 0.85 && context.pacerState(sigh, 2.5).fullness < 1.0);
assert.equal(context.pacerState(sigh, 3.5).phase, 'exhale');

// 3. NDJSON chunk parser handles split lines across chunks and skips blanks/garbage.
const part1 = context.parseLiveNdjsonChunk('', '{"status":"live"}\n{"bpm":62,"ibi_');
assert.equal(part1.messages.length, 1);
assert.equal(part1.messages[0].status, 'live');
const part2 = context.parseLiveNdjsonChunk(
  part1.carry,
  'ms":968,"smoothed_bpm":62.0}\n\nnot-json\n{"done":true,"ended":"completed","summary":{"clean_beats":60}}\n',
);
assert.equal(part2.carry, '');
assert.equal(part2.messages.length, 2);
assert.equal(part2.messages[0].bpm, 62);
assert.equal(part2.messages[1].done, true);
assert.equal(part2.messages[1].summary.clean_beats, 60);

// 4. End-of-stream biofeedback summary formatter.
const txt = context.formatLiveBioSummary({
  total_beats: 180,
  clean_beats: 175,
  avg_bpm: 61.4,
  pre_rmssd_ms: 28.0,
  post_rmssd_ms: 42.5,
  delta_rmssd_ms: 14.5,
  mean_rsa_bpm: 7.8,
});
assert(txt.includes('175/180 clean'));
assert(txt.includes('avg 61 bpm'));
assert(txt.includes('RMSSD 28 → 43 ms (+14.5)'));
assert(txt.includes('RSA 7.8 bpm'));

console.log('Biofeedback web helper checks passed');
