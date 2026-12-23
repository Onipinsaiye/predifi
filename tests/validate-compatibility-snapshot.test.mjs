import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';

import {
  buildCompatibilitySnapshot,
  migrationNotesPresent,
} from '../scripts/validate-compatibility-snapshot.mjs';

function specWithRoute(route) {
  return {
    openapi: '3.1.0',
    info: { title: 'PrediFi API', version: '1.0.0' },
    paths: route
      ? {
          [route]: {
            get: {
              operationId: 'getRoute',
              responses: { 200: { description: 'ok' } },
            },
          },
        }
      : {},
    components: {},
  };
}

function writeDescriptor(directory, contract, spec) {
  fs.writeFileSync(
    path.join(directory, `${contract}-descriptor.json`),
    JSON.stringify({
      contract,
      spec: { data: spec },
    }),
  );
}

test('marks removed API operations as breaking', () => {
  const snapshot = buildCompatibilitySnapshot({
    apiBefore: specWithRoute('/api/v1/legacy'),
    apiAfter: specWithRoute(null),
  });

  assert.equal(snapshot.summary.breaking, 1);
  assert.equal(snapshot.migration_notes_required, true);
});

test('marks changed contract specs as breaking', () => {
  const temporary = fs.mkdtempSync(path.join(os.tmpdir(), 'predifi-compat-'));
  const before = path.join(temporary, 'before');
  const after = path.join(temporary, 'after');
  fs.mkdirSync(before);
  fs.mkdirSync(after);
  writeDescriptor(before, 'predifi_contract', 'old-spec');
  writeDescriptor(after, 'predifi_contract', 'new-spec');

  const snapshot = buildCompatibilitySnapshot({
    contractBeforeDirectory: before,
    contractAfterDirectory: after,
  });

  assert.equal(snapshot.summary.breaking, 1);
  assert.equal(snapshot.contracts[0].kind, 'contract_spec_changed');
});

test('migration notes require an explicit section', () => {
  const temporary = fs.mkdtempSync(path.join(os.tmpdir(), 'predifi-notes-'));
  const notes = path.join(temporary, 'pr-body.md');
  fs.writeFileSync(notes, 'Summary\n\nMigration notes:\n- Update clients\n');

  assert.equal(migrationNotesPresent(notes), true);
  assert.equal(migrationNotesPresent(path.join(temporary, 'missing.md')), false);
});
