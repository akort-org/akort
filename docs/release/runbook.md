# Release runbook

This guide is for the owner of the Akort releases. It covers the one-time setup, each release, and what to do when a step fails.

Handle every key yourself, on a trusted machine. Never paste a key, password or certificate into an agent session, an issue or a chat.

## How a release works

1. A push to `main` runs CI (`ci.yml`).
2. The `Release candidate` workflow (`release.yml`) builds, signs and tests everything **once**. It stores the result as the artifact `release-candidate` and prints three values in the run summary.
3. You promote that candidate. Promotion rebuilds nothing. It downloads the stored files, checks them against the three values, and publishes those exact bytes.

A candidate holds four native archives, two browser extension packages with their manifest, four server images, the Android APK and, when Apple signing is on, the iOS build. The list is in `scripts/release/inventory.py`. One file too many or too few stops the release. The `.ipa` goes to TestFlight only.

The Windows build is an experiment. It may fail, and it is never published.

## One-time setup

### 1. GitHub environments

| Environment | Limit it to | Required reviewer |
|---|---|---|
| `release-signing` | branch `main` and tags `v*` | you |
| `release` | tags `v*` | you |

All keys below belong in `release-signing`, not in the repository secrets. GitHub asks for your approval several times during one run, because each job that uses the environment waits for it.

### 2. Update signing key

Installed copies accept an update only when it is signed with this key.

1. Create the key. The command prints only the public key and refuses to overwrite a file:
   ```sh
   python3 -m pip install -r scripts/release/requirements.txt
   python3 scripts/release/manifest.py keygen --output-seed ~/akort-release.seed
   ```
2. Store the private seed in GitHub:
   ```sh
   gh secret set AKORT_RELEASE_SIGNING_KEY --env release-signing < ~/akort-release.seed
   ```
3. Put the printed public key into `RELEASE_SIGNING_PUBLIC_KEY_B64URL` in `daemon/updater/src/updater/manifest.rs`, and commit it.
4. Check it: `scripts/release/check-versions.sh --require-release-key`
5. Copy the seed to two offline places, check that both can be read, then delete `~/akort-release.seed`.

**If you lose this key**, installed copies can never update themselves again. v0.1.0 cannot switch to a new key. Every user would have to install again by hand.

**If someone else gets this key**, they can sign updates that installed copies trust. Delete the GitHub secret, publish nothing more with it, tell users to install again, and ship a build with a new key.

### 3. Apple

You need a paid Apple developer account.

1. Register the app id `dev.akort.mobile` with push notifications.
2. Create the app record in App Store Connect and a TestFlight group. Answer the export-compliance question: the app uses encryption.
3. Create a **Developer ID Application** certificate (macOS), an **Apple Distribution** certificate (iOS), an App Store provisioning profile for `dev.akort.mobile` with push, and an App Store Connect API key.
4. Set these in `release-signing`:

| Name | Kind | Content |
|---|---|---|
| `AKORT_APPLE_SIGNING` | variable | `required` or `off`; anything else stops the run |
| `APPLE_TEAM_ID` | variable | your team id |
| `APPLE_DEVELOPER_ID_P12` | secret | Developer ID Application certificate with its private key, as base64 |
| `APPLE_DEVELOPER_ID_P12_PASSWORD` | secret | its export password |
| `APPLE_DISTRIBUTION_P12` | secret | Apple Distribution certificate with its private key, as base64 |
| `APPLE_DISTRIBUTION_P12_PASSWORD` | secret | its export password |
| `APPLE_IOS_PROFILE` | secret | the provisioning profile, as base64 |
| `APPLE_API_KEY_P8` | secret | the text of the `.p8` file, **not** base64 |
| `APPLE_API_KEY_ID`, `APPLE_API_ISSUER_ID` | secrets | shown beside the API key |

Set files through a pipe, so nothing lands in your shell history:

```sh
base64 < developer-id.p12 | gh secret set APPLE_DEVELOPER_ID_P12 --env release-signing
gh secret set APPLE_API_KEY_P8 --env release-signing < AuthKey.p8
gh secret set APPLE_DEVELOPER_ID_P12_PASSWORD --env release-signing   # asks for the value
gh variable set AKORT_APPLE_SIGNING --env release-signing --body required
```

The provisioning profile expires after a year. Put the date in your calendar.

With `off`, the macOS binaries are unsigned and there is no iOS build. The run summary and the release notes say so. macOS is then expected to block a copy that was downloaded in a browser.

### 4. Android

1. Create a signing key with `keytool -genkeypair -keystore akort.keystore -alias akort -keyalg RSA -keysize 4096 -validity 10000`.
2. Back it up like the update key, in two offline places.
3. Set in `release-signing`: the secrets `ANDROID_KEYSTORE_B64` (base64), `ANDROID_KEYSTORE_PASSWORD`, `ANDROID_KEY_ALIAS` and `ANDROID_KEY_PASSWORD`, and the variable `ANDROID_CERT_SHA256`. `keytool -list -v -keystore akort.keystore` shows that fingerprint.

**If you lose this key**, Android refuses new versions as updates. Users must remove the app and install it again.

## Every release

### 1. Prepare

1. Set the version in every file that carries it, and check with `scripts/release/check-versions.sh --require-release-key`. For `0.1.0-rc.1`, iOS uses `0.1.0`, because Apple accepts only numbers.
2. Push to `main`, and wait until CI is green on that exact commit.

### 2. Build the candidate

1. Tag the same commit and push the tag:
   ```sh
   git tag v0.1.0-rc.1 <commit>
   git push origin v0.1.0-rc.1
   ```
2. Approve the `release-signing` jobs when GitHub asks.
3. When the run is green, note these values from its summary: `run_id`, `source_sha`, `artifacts.sha256`.

Candidates are kept for 30 days. Promote before that, or build a new one.

### 3. Promote

1. Open **Actions → Release candidate → Run workflow**.
2. Select the **tag**, not `main`.
3. Set the mode to `release` and fill in the values:

| Field | Value from the summary |
|---|---|
| `candidate_run_id` | `run_id` |
| `certified_source_sha` | `source_sha` |
| `certified_artifacts_sha256` | `artifacts.sha256` |

4. Approve the jobs. GitHub is published first, then the iOS build goes to TestFlight.

Do not change `AKORT_APPLE_SIGNING` between the candidate and its promotion. Promotion would stop with an inventory mismatch.

### Prereleases

A version with a suffix, such as `0.1.0-rc.1`, is published as a prerelease. `releases/latest` ignores it, so the installer does not pick it unless someone asks for that version.

## The first release, v0.1.0

1. In GitHub (**Settings → Rules → Rulesets**), add a tag ruleset for `v*` that forbids updating (moving) or deleting matching tags. This is the owner's to set before the first public release: the publishing script checks the tag right before it publishes, and only a GitHub tag ruleset closes the moment in between.
2. Publish `v0.1.0-rc.1` and `v0.1.0-rc.2`. Before that, tests 1–38 and 40–44 of the Wave D test matrix must be green. Both must contain Wave B's L13 (shim protocol 2) and L1 (its Claude client).
3. On one Linux and one Mac machine, make a **fresh install** of rc.1. Start a Claude agent and let it finish one turn. On macOS, first turn on the setting for uncontained local agents; without it macOS refuses the agent.
4. Set the manifest URL to the one of rc.2, and update. All five programs must show the new version, and the same agent must go on. This is test 39.
5. Only when that worked on both machines: tag `v0.1.0`, let the candidate build, install it fresh on both, then promote it.

Before you update your own development host, stop it and move `~/.local/state/akort` aside. The new version cannot read the old database. Imported threads can be imported again; work created only in Akort is not carried over.

## After changing the installer

akort.dev serves `apps/landing/public/install.sh`, which is a **copy** of `install.sh` in the root folder. After every change to the root file, copy it over and publish the site. Otherwise users never get the change:

```sh
cp install.sh apps/landing/public/install.sh
```

## When a step fails

Nothing is published before promotion, so a failed candidate run does no harm.

| What failed | What to do |
|---|---|
| Require green CI | Wait for CI on `main`, or fix it. If a newer push cancelled the CI run, re-run it. Then re-run the failed job. |
| Version gate | The message names the file. An empty release key means setup step 2 is not done. |
| Read the Apple signing mode | Set `AKORT_APPLE_SIGNING` to `required` or `off`. |
| Test-only features | A release dependency turns on a test feature. Fix that. Never remove the check. |
| Smoke test and size gate | The log shows the end of the akortd log, or the size and its limit. Raise a limit only when you know what grew. |
| Sign macOS | "Expected exactly one identity": wrong certificate type, wrong team, expired, or exported without its private key. "Notarization ended with": Apple's log follows in the output. If Apple's service was down, re-run the job. |
| Android or iOS build | Usually a missing secret or an expired profile. The message names it. |
| Inventory mismatch while assembling | A build produced too few or too many files. The message lists them. |
| Windows | Ignore it for the release. |
| Verification during promotion | Nothing was published by this job. Check the three values, the selected tag and `AKORT_APPLE_SIGNING`. If all are right, the files are not the certified ones: do not promote, and build a new candidate. |
| Publishing on GitHub | Re-run the failed job. If a draft was left behind, it deletes that draft by id and publishes a complete release from scratch; if the release is already public with the same files and marks, it succeeds without changing anything; if it is public with other files, publish a new version. |
| Upload to TestFlight | The GitHub release is already public and stays valid. Re-run only this job. If Apple says that the build number exists, the build has already arrived. |

A code fix always needs a new commit, a green CI run and a new version, such as `rc.2`. Never move a tag that was published.
