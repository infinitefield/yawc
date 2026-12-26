import { $ } from "https://deno.land/x/dax/mod.ts";
import { sleep } from "https://deno.land/x/sleep/mod.ts";

const pwd = new URL(".", import.meta.url).pathname;

const AUTOBAHN_TESTSUITE_DOCKER =
  "crossbario/autobahn-testsuite:25.10.1@sha256:519915fb568b04c9383f70a1c405ae3ff44ab9e35835b085239c258b6fac3074";

// PyPy picks its nursery size from the CPU cache, and the memory wstest uses grows
// with it. Without a fixed size, wstest can fill a 16 GB runner and get killed.
const PYPY_GC_NURSERY = "1M";

const CONTAINER_NAME = "fuzzingserver";
const CLIENT_EXE = "target/release/examples/autobahn_client";
const WITH_ZLIB = Deno.args[0] === "zlib";

async function containerExists(name) {
  const result =
    await $`docker ps -a --filter name=^/${name}$ --format "{{.Names}}"`
      .quiet();
  return result.stdout.trim().length > 0;
}

async function containerRunning(name) {
  const result =
    await $`docker ps --filter name=^/${name}$ --format "{{.Names}}"`.quiet();
  return result.stdout.trim().length > 0;
}

async function ensureClientBuilt() {
  console.log("Building autobahn_client...");
  if (WITH_ZLIB) {
    console.log("Building with zlib compression support");
    await $`cargo build --release --example autobahn_client --features zlib`;
  } else {
    console.log("Building without zlib compression support");
    await $`cargo build --release --example autobahn_client`;
  }
}

try {
  // Start
  if (await containerExists(CONTAINER_NAME)) {
    if (await containerRunning(CONTAINER_NAME)) {
      console.log(
        `Autobahn ${CONTAINER_NAME} docker container already running: skipping startup.`,
      );
    } else {
      console.log(
        `Autobahn ${CONTAINER_NAME} docker container exists but is stopped. Starting it.`,
      );
      await $`docker start ${CONTAINER_NAME}`;
      await sleep(5);
    }
  } else {
    console.log(`Starting Autobahn ${CONTAINER_NAME} docker container...`);
    await $`docker run --detach --name ${CONTAINER_NAME} \
      -v ${pwd}/fuzzingserver.json:/fuzzingserver.json:ro \
      -v ${pwd}/reports:/reports \
      -p 9001:9001 \
      --env PYPY_GC_NURSERY=${PYPY_GC_NURSERY} \
      ${AUTOBAHN_TESTSUITE_DOCKER} \
      wstest -m fuzzingserver -s fuzzingserver.json`;

    // sleep long because it might take a while to pull the files
    await sleep(30);
  }

  await ensureClientBuilt();
  await $`${CLIENT_EXE}`.env("RUST_BACKTRACE", "full");

  const { yawc } = JSON.parse(
    Deno.readTextFileSync("./autobahn/reports/client/index.json"),
  );

  const result = Object.values(yawc);

  function failed(name) {
    return (
      name !== "OK" &&
      name !== "INFORMATIONAL" &&
      name !== "NON-STRICT" &&
      name !== "UNIMPLEMENTED"
    );
  }

  const failedtests = result.filter((outcome) => failed(outcome.behavior));

  console.log(
    `%c${result.length - failedtests.length} / ${result.length} tests OK`,
    `color: ${failedtests.length === 0 ? "green" : "red"}`,
  );

  Deno.exitCode = failedtests.length === 0 ? 0 : 1;
} catch (error) {
  // Show whether the server died, and why, before its container is removed.
  await $`docker inspect --format "running={{.State.Running}} exit={{.State.ExitCode}} oom={{.State.OOMKilled}}" ${CONTAINER_NAME}`
    .noThrow();
  await $`docker logs --tail 50 ${CONTAINER_NAME}`.noThrow();
  throw error;
} finally {
  if (await containerExists(CONTAINER_NAME)) {
    await $`docker rm --force ${CONTAINER_NAME}`;
  }
}
