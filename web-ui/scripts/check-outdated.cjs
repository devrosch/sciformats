const { spawnSync } = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');

const allowlistPath = path.join(__dirname, '..', 'outdated-allowlist.json');
const allowlist = JSON.parse(fs.readFileSync(allowlistPath, 'utf8'));
const result = spawnSync('npm', ['outdated', '--json'], {
  encoding: 'utf8',
});

if (result.error) {
  throw result.error;
}

if (result.status !== 0 && result.status !== 1) {
  process.stderr.write(result.stderr);
  process.stderr.write(`npm outdated exited with status ${result.status}\n`);
  process.exit(1);
}

if (!result.stdout.trim()) {
  process.stderr.write(result.stderr);
  throw new Error('npm outdated returned no JSON output.');
}

let outdated;
try {
  outdated = JSON.parse(result.stdout);
} catch (error) {
  process.stderr.write(result.stderr);
  throw new Error('npm outdated did not return valid JSON.', { cause: error });
}

if (!outdated || typeof outdated !== 'object' || Array.isArray(outdated)) {
  throw new Error('npm outdated returned an unexpected JSON value.');
}

const failures = [];
for (const [name, entry] of Object.entries(allowlist)) {
  const actual = outdated[name];
  if (!actual) {
    failures.push(
      `${name} is allowlisted but is no longer reported as outdated.`,
    );
  } else if (
    actual.current !== entry.current ||
    actual.latest !== entry.latest
  ) {
    failures.push(
      `${name} changed from the allowlisted current/latest versions ` +
        `${entry.current}/${entry.latest} to ${actual.current}/${actual.latest}.`,
    );
  }
}

for (const [name, actual] of Object.entries(outdated)) {
  if (!Object.hasOwn(allowlist, name)) {
    failures.push(
      `${name} is outdated (${actual.current} -> ${actual.latest}) and is not allowlisted.`,
    );
  }
}

if (failures.length > 0) {
  process.stderr.write(`${failures.join('\n')}\n`);
  process.exit(1);
}

if (Object.keys(outdated).length === 0) {
  console.log('All dependencies are up to date.');
} else {
  console.log(
    `Only documented, version-matched outdated dependencies remain: ${Object.keys(outdated).join(', ')}.`,
  );
}
