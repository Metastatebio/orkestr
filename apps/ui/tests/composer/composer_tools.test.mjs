import test from 'node:test';
import assert from 'node:assert/strict';
import { enterSends, installEnterSend } from '../../src/composer/composer_keys.mjs';
import { carriesFiles, installDropZone, installPasteAttach, pasteIntoBox, pastedFiles } from '../../src/files/attach_files.mjs';

const key = (extra = {}) => ({ key: 'Enter', shiftKey: false, altKey: false, ctrlKey: false, metaKey: false, isComposing: false, keyCode: 13, ...extra });

test('Enter sends; Shift+Enter, modifiers and IME composition do not', () => {
  assert.equal(enterSends(key()), true);
  assert.equal(enterSends(key({ shiftKey: true })), false);
  assert.equal(enterSends(key({ isComposing: true })), false);
  assert.equal(enterSends(key({ keyCode: 229 })), false);
  assert.equal(enterSends(key({ ctrlKey: true })), false);
  assert.equal(enterSends(key({ key: 'a' })), false);
});

test('installed handler submits the form once and leaves other keys alone', () => {
  let submitted = 0, prevented = 0, listener;
  const submit = { disabled: false };
  const textarea = { dataset: {}, form: { querySelector: () => submit, requestSubmit: () => { submitted++; } },
    addEventListener: (_, cb) => { listener = cb; } };
  assert.equal(installEnterSend(textarea), true);
  assert.equal(installEnterSend(textarea), false, 'installs once');
  listener({ ...key(), preventDefault: () => prevented++ });
  listener({ ...key({ shiftKey: true }), preventDefault: () => prevented++ });
  listener({ ...key({ isComposing: true }), preventDefault: () => prevented++ });
  assert.deepEqual([submitted, prevented], [1, 1]);
  submit.disabled = true;
  listener({ ...key(), preventDefault: () => prevented++ });
  assert.equal(submitted, 1, 'a busy composer does not send again');
});

test('only file drags and text-free pastes attach', () => {
  assert.equal(carriesFiles({ types: ['Files'] }), true);
  assert.equal(carriesFiles({ types: ['text/plain'] }), false);
  assert.equal(carriesFiles(null), false);
  const image = { name: 'shot.png' };
  assert.deepEqual(pastedFiles({ types: ['Files'], files: [image] }), [image]);
  assert.deepEqual(pastedFiles({ types: ['text/plain', 'Files'], files: [image] }), [], 'text paste stays text');
  assert.deepEqual(pastedFiles({ types: ['text/plain'], files: [] }), []);
});

test('drop zone highlights, hands over dropped files and uninstalls', async () => {
  const listeners = target => { const map = {}; return Object.assign(target, {
    addEventListener: (type, cb) => { map[type] = cb; }, removeEventListener: (type, cb) => { if (map[type] === cb) delete map[type]; }, map }); };
  const classes = new Set();
  const doc = listeners({});
  const zone = listeners({ ownerDocument: doc, contains: node => node === 'inside',
    classList: { toggle: (name, on) => (on ? classes.add(name) : classes.delete(name)) } });
  const textarea = listeners({});
  const sent = [];
  const off = installDropZone(zone, textarea, batch => sent.push(batch), async files => files.map(f => f.name));
  const file = name => ({ name });
  let prevented = 0;
  const event = (types, files = []) => ({ dataTransfer: { types, files, dropEffect: '' }, preventDefault: () => prevented++, target: 'inside' });
  zone.map.dragenter(event(['Files'])); zone.map.dragenter(event(['Files']));
  assert.ok(classes.has('drop-active'));
  zone.map.dragleave(event(['Files']));
  assert.ok(classes.has('drop-active'), 'leaving a child keeps the highlight');
  await zone.map.drop(event(['Files'], [file('a.txt'), file('b.txt')]));
  assert.ok(!classes.has('drop-active'));
  assert.deepEqual(sent[0], ['a.txt', 'b.txt']);
  const before = prevented;
  zone.map.dragover(event(['text/plain']));
  assert.equal(prevented, before, 'text drags are left to the browser');
  const outside = { ...event(['Files']), target: 'sidebar' };
  doc.map.drop(outside);
  assert.equal(prevented, before + 1, 'a file dropped elsewhere does not navigate away');
  await textarea.map.paste({ clipboardData: { types: ['Files'], files: [file('shot.png')] }, preventDefault: () => prevented++ });
  assert.deepEqual(sent[1], ['shot.png']);
  off();
  assert.deepEqual([Object.keys(zone.map), Object.keys(textarea.map), Object.keys(doc.map)], [[], [], []]);
});

test('a paste with text into the Paste text box attaches the whole box at once (ORK-811)', () => {
  const clip = text => ({ getData: type => (type === 'text/plain' ? text : '') });
  assert.equal(pasteIntoBox({ value: '', selectionStart: 0, selectionEnd: 0 }, clip('Synthetic note')), 'Synthetic note');
  assert.equal(pasteIntoBox({ value: 'typed  end', selectionStart: 6, selectionEnd: 6 }, clip('pasted')), 'typed pasted end');
  assert.equal(pasteIntoBox({ value: 'abcdef', selectionStart: 1, selectionEnd: 4 }, clip('X')), 'aXef', 'a selection is replaced');
  assert.equal(pasteIntoBox({ value: 'typed' }, clip(' more')), 'typed more', 'no caret: appended');
  for (const empty of [clip(''), clip('  \n\t'), null, { getData: () => undefined }])
    assert.equal(pasteIntoBox({ value: 'kept' }, empty), null, 'a paste without text is left to the browser');

  const listeners = {}, sent = [];
  const box = { value: 'Typed: ', selectionStart: 7, selectionEnd: 7, dataset: {},
    addEventListener: (name, cb) => { listeners[name] = cb; }, removeEventListener: name => { delete listeners[name]; } };
  const off = installPasteAttach(box, text => sent.push(text));
  assert.equal(box.dataset.pasteAttach, 'on');
  let prevented = 0;
  listeners.paste({ clipboardData: clip(''), preventDefault: () => prevented++ });
  listeners.paste({ clipboardData: { types: ['Files'], files: [{}], getData: () => '' }, preventDefault: () => prevented++ });
  assert.deepEqual([sent, prevented, box.value], [[], 0, 'Typed: '], 'an empty paste does nothing');
  listeners.paste({ clipboardData: clip('Synthetic pasted text'), preventDefault: () => prevented++ });
  assert.deepEqual([sent, prevented, box.value], [['Typed: Synthetic pasted text'], 1, 'Typed: Synthetic pasted text'], 'one paste, one attach');
  off();
  assert.deepEqual([Object.keys(listeners), box.dataset.pasteAttach], [[], undefined]);
});
