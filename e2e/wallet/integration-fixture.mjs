import { createHash } from "node:crypto";
import { existsSync, readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import assert from "node:assert/strict";
import { Keypair } from "@stellar/stellar-sdk";
import { selectNetwork } from "./network-profile.mjs";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "../..");

export const FIXTURE_INITIAL_STATE = Object.freeze({
  poolId: 0,
  outcomeStakes: Object.freeze([0n, 0n]),
});

const contractArtifacts = Object.freeze({
  access: "access_control",
  core: "predifi_contract",
});

function artifactPath(name) {
  const path = join(root, "contract", "target", "wasm32v1-none", "release", `${name}.wasm`);
  if (!existsSync(path)) {
    throw new Error(`Built ${name}.wasm was not found at ${path}`);
  }
  return path;
}

function artifactDigest(path) {
  return createHash("sha256").update(readFileSync(path)).digest("hex");
}

export async function createSorobanFixture({
  server,
  configDir,
  command,
  networkId,
  reportedNetwork,
}) {
  const networkProfile = selectNetwork(networkId);
  const network = `wallet-e2e-${networkProfile.id}`;
  assert.equal(
    reportedNetwork?.passphrase,
    networkProfile.passphrase,
    `RPC network mismatch for ${networkProfile.id}; refusing funding or deployment`,
  );

  const cli = (...args) => command("stellar", ["--config-dir", configDir, ...args]);
  cli("network", "add", network, "--rpc-url", networkProfile.rpcUrl,
    "--network-passphrase", networkProfile.passphrase);
  command("stellar", ["contract", "build"], join(root, "contract"));
  command("stellar", ["--config-dir", configDir, "keys", "generate", "admin", "--as-secret"], root, true);
  const admin = cli("keys", "address", "admin");
  await server.fundAddress(admin, networkProfile.friendbotUrl);
  const wallet = Keypair.random();
  await server.fundAddress(wallet.publicKey(), networkProfile.friendbotUrl);

  const artifactPaths = Object.fromEntries(
    Object.entries(contractArtifacts).map(([role, name]) => [role, artifactPath(name)]),
  );
  const artifactDigests = Object.fromEntries(
    Object.entries(artifactPaths).map(([role, path]) => [role, artifactDigest(path)]),
  );
  const base = ["--source", "admin", "--network", network];
  const deploy = (role) => cli("contract", "deploy", "--wasm", artifactPaths[role], ...base);
  const access = deploy("access");
  const core = deploy("core");
  const token = cli("contract", "id", "asset", "--asset", "native", "--network", network);
  try {
    await server.getContractInstance(token);
  } catch {
    cli("contract", "asset", "deploy", "--asset", "native", ...base);
  }
  const invoke = (id, method, ...args) =>
    cli("contract", "invoke", "--id", id, ...base, "--", method, ...args);

  invoke(access, "init", "--admin", admin);
  invoke(access, "assign_role", "--admin_caller", admin, "--user", admin, "--role", "Operator");
  invoke(core, "init", "--access_control", access, "--treasury", admin,
    "--fee_bps", "100", "--resolution_delay", "0", "--min_pool_duration", "0",
    "--max_predictions_per_user", "0");
  invoke(core, "add_token_to_whitelist", "--admin", admin, "--token", token);
  const baseConfig = {
    start_time: 0,
    description: "Local wallet signing test",
    metadata_url: "",
    min_stake: "1",
    max_stake: "0",
    min_total_stake: "1",
    max_total_stake: "0",
    initial_liquidity: "0",
    required_resolutions: 1,
    private: false,
    whitelist_key: null,
    outcome_descriptions: ["Yes", "No"],
  };
  const createPool = async (secondsFromNow, configOverrides = {}) => {
    const ledgerTime = Number((await server.getLatestLedger()).closeTime);
    assert.ok(Number.isSafeInteger(ledgerTime), "RPC returned an invalid ledger close time");
    const config = { ...baseConfig, ...configOverrides };
    const id = Number(JSON.parse(invoke(core, "create_pool", "--creator", admin,
      "--end_time", String(ledgerTime + secondsFromNow), "--token", token,
      "--options_count", "2", "--category", "Tech", "--config", JSON.stringify(config))));
    return { id, endTime: ledgerTime + secondsFromNow };
  };

  const settlementPool = await createPool(3_600);
  assert.equal(settlementPool.id, FIXTURE_INITIAL_STATE.poolId, "Fresh contract must start at pool 0");
  return {
    core,
    admin,
    token,
    wallet,
    invoke,
    createPool,
    poolId: settlementPool.id,
    artifactDigests,
  };
}
