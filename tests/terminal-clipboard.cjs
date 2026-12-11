// Focused OSC 52 decoding checks; no clipboard or live terminal is touched.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const source = fs.readFileSync(path.join(__dirname, '../src/web/app.js'), 'utf8');
const start = source.indexOf('function decodeOsc52Clipboard(data) {');
const end = source.indexOf('\nfunction attachTerminal(info) {', start);
assert.ok(start >= 0 && end > start);
const decode = vm.runInNewContext(`${source.slice(start, end)}\ndecodeOsc52Clipboard`, {
  atob, TextDecoder, Uint8Array,
});
const osc = (selector, text) => `${selector};${Buffer.from(text).toString('base64')}`;
assert.equal(decode(osc('c', 'hello 🌍')), 'hello 🌍');
assert.equal(decode(osc('', 'empty selector')), 'empty selector');
assert.equal(decode('c;?'), null); // Clipboard reads are ignored.
assert.equal(decode(osc('p', 'primary')), null);
assert.equal(decode('c;%%%'), null);
assert.equal(decode('c;/w=='), null); // Invalid UTF-8.
assert.equal(decode(osc('c', 'x'.repeat(1_048_577))), null);
assert.equal(decode(osc('c', 'x'.repeat(1_048_576))), 'x'.repeat(1_048_576));
console.log('PASS: UTF-8, selectors, clipboard-read rejection, invalid encoding, 1 MiB bound.');
