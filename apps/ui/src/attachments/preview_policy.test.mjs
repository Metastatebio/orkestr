import test from 'node:test';
import assert from 'node:assert/strict';
import {downloadType} from './preview_policy.mjs';
test('active types are saved as plain bytes',()=>{
  for(const type of ['text/html','image/svg+xml','application/javascript','application/xhtml+xml'])assert.equal(downloadType(type),'application/octet-stream');
  assert.equal(downloadType('application/pdf'),'application/pdf');assert.equal(downloadType('image/png'),'image/png');
});
