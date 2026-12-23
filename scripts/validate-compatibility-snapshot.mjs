#!/usr/bin/env node

import fs from 'node:fs';
import path from 'node:path';
import { createHash } from 'node:crypto';
import { diffSpecs } from './generate-api-changelog.mjs';

function readJson(filePath) {
  return JSON.parse(fs.readFileSync(filePath, 'utf8'));
}

function descriptorMap(directory) {
  const result = new Map();
  if (!directory) return result;

  for (const entry of fs.readdirSync(directory, { withFileTypes: true })) {
    if (!entry.isFile() || !entry.name.endsWith('-descriptor.json')) continue;
    const descriptor = readJson(path.join(directory, entry.name));
    if (typeof descriptor.contract !== 'string') {
      throw new TypeError(`${entry.name} is missing a contract name`);
    }
    result.set(descriptor.contract, descriptor);
  }
  return result;
}

function specHash(descriptor) {
  return createHash('sha256')
    .update(String(descriptor?.spec?.data ?? ''))
    .digest('hex');
}

export function compareContractDescriptors(beforeDirectory, afterDirectory) {
  const before = descriptorMap(beforeDirectory);
  const after = descriptorMap(afterDirectory);
  const changes = [];

  for (const contract of [...new Set([...before.keys(), ...after.keys()])].sort()) {
    const beforeDescriptor = before.get(contract);
    const afterDescriptor = after.get(contract);

    if (!beforeDescriptor) {
      changes.push({
        contract,
        kind: 'contract_added',
        severity: 'compatible',
      });
      continue;
    }
    if (!afterDescriptor) {
      changes.push({
        contract,
        kind: 'contract_removed',
        severity: 'breaking',
      });
      continue;
    }

    const beforeSpec = beforeDescriptor.spec?.data;
    const afterSpec = afterDescriptor.spec?.data;
    if (beforeSpec !== afterSpec) {
      changes.push({
        contract,
        kind: 'contract_spec_changed',
        severity: 'breaking',
        before_spec_sha256: specHash(beforeDescriptor),
        after_spec_sha256: specHash(afterDescriptor),
      });
    }
  }

  return changes;
}

export function buildCompatibilitySnapshot({
  apiBefore,
  apiAfter,
  contractBeforeDirectory,
  contractAfterDirectory,
}) {
  const api = apiBefore && apiAfter
    ? diffSpecs(apiBefore, apiAfter)
    : null;
  const contracts = compareContractDescriptors(
    contractBeforeDirectory,
    contractAfterDirectory,
  );
  const apiBreaking = api?.summary?.breaking ?? 0;
  const contractBreaking = contracts.filter(
    (change) => change.severity === 'breaking',
  ).length;
  const breaking = apiBreaking + contractBreaking;

  return {
    schema_version: 1,
    format: 'predifi-compatibility-snapshot',
    api: api
      ? {
          from: api.from,
          to: api.to,
          summary: api.summary,
        }
      : null,
    contracts,
    summary: {
      breaking,
      compatible:
        (api?.summary?.compatible ?? 0)
        + contracts.filter((change) => change.severity === 'compatible').length,
    },
    migration_notes_required: breaking > 0,
  };
}

export function migrationNotesPresent(filePath) {
  if (!filePath || !fs.existsSync(filePath)) return false;
  const body = fs.readFileSync(filePath, 'utf8');
  return /^Migration notes\s*:/im.test(body);
}

function parseArgs(argv) {
  const args = {};
  for (let index = 0; index < argv.length; index += 1) {
    const argument = argv[index];
    switch (argument) {
      case '--api-from':
        args.apiFrom = argv[++index];
        break;
      case '--api-to':
        args.apiTo = argv[++index];
        break;
      case '--contract-from-dir':
        args.contractFromDirectory = argv[++index];
        break;
      case '--contract-to-dir':
        args.contractToDirectory = argv[++index];
        break;
      case '--migration-notes':
        args.migrationNotes = argv[++index];
        break;
      case '--out':
        args.out = argv[++index];
        break;
      case '--help':
      case '-h':
        args.help = true;
        break;
      default:
        throw new Error(`unknown argument ${JSON.stringify(argument)}`);
    }
  }
  return args;
}

function printHelp(stream) {
  stream.write(
    [
      'predifi-compatibility-snapshot — validate API and contract compatibility',
      '',
      'USAGE:',
      '  node scripts/validate-compatibility-snapshot.mjs [options]',
      '',
      'OPTIONS:',
      '  --api-from PATH             Previous OpenAPI JSON',
      '  --api-to PATH               Current OpenAPI JSON',
      '  --contract-from-dir PATH    Previous release descriptor directory',
      '  --contract-to-dir PATH      Current descriptor directory',
      '  --migration-notes PATH      PR body or migration notes file',
      '  --out PATH                  Write snapshot JSON (default: stdout)',
      '  -h, --help                  Show this help',
      '',
    ].join('\n'),
  );
}

export function main(argv = process.argv.slice(2), io = {
  stdout: process.stdout,
  stderr: process.stderr,
}) {
  let args;
  try {
    args = parseArgs(argv);
  } catch (error) {
    io.stderr.write(`error: ${error.message}\n`);
    return 2;
  }
  if (args.help) {
    printHelp(io.stdout);
    return 0;
  }

  try {
    const apiBefore = args.apiFrom ? readJson(args.apiFrom) : null;
    const apiAfter = args.apiTo ? readJson(args.apiTo) : null;
    if ((apiBefore && !apiAfter) || (!apiBefore && apiAfter)) {
      throw new Error('--api-from and --api-to must be provided together');
    }
    if (
      (args.contractFromDirectory && !args.contractToDirectory)
      || (!args.contractFromDirectory && args.contractToDirectory)
    ) {
      throw new Error(
        '--contract-from-dir and --contract-to-dir must be provided together',
      );
    }

    const snapshot = buildCompatibilitySnapshot({
      apiBefore,
      apiAfter,
      contractBeforeDirectory: args.contractFromDirectory,
      contractAfterDirectory: args.contractToDirectory,
    });
    const output = `${JSON.stringify(snapshot, null, 2)}\n`;
    if (args.out && args.out !== '-') {
      fs.writeFileSync(args.out, output);
    } else {
      io.stdout.write(output);
    }

    if (
      snapshot.migration_notes_required
      && !migrationNotesPresent(args.migrationNotes)
    ) {
      io.stderr.write(
        'breaking compatibility changes require a "Migration notes:" section\n',
      );
      return 1;
    }
    return 0;
  } catch (error) {
    io.stderr.write(`error: ${error.message}\n`);
    return 2;
  }
}

if (process.argv[1] && path.resolve(process.argv[1]) === path.resolve(new URL(import.meta.url).pathname)) {
  process.exitCode = main();
}
