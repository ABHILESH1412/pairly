# Releasing Pairly

Each release ships, on GitHub Releases:
- **a signed Android APK**;
- **the Windows installer**, with the signature and `latest.json` its updates need;
- **a Flatpak** for every Linux distribution, and **a prebuilt Linux bundle** (x86_64): unpack it
  and run `make install activate`;
- **the Arch package recipe** (`PKGBUILD` and `pairly.install`), which builds from the
  release's source tarball;
- `SHA256SUMS` for the downloads.

Everything is built, signed and published by GitHub's machines
(`.github/workflows/release.yml`), free for a public repository. Your PC only changes the version
number and pushes a tag.

Steps 1 to 4 are done once. After that, every release is step 5: one command.

## 1. Put the code on GitHub (once)

1. Create an empty **public** repository named `pairly` at <https://github.com/new>. Don't add a
   README or licence; the code has both.
2. Push the code:

   ```sh
   git remote add origin git@github.com:ABHILESH1412/pairly.git
   git push -u origin main
   ```

## 2. Create the Android release key (once, and keep it forever)

Android only installs an update if it's signed with **the same key** as the installed app.
**If you lose this key or its password, you can never update the app.** People would have to
uninstall it and pair again.

1. Create the key. It asks for a password, so pick a strong one and save it in your password
   manager:

   ```sh
   /opt/android-studio/jbr/bin/keytool -genkeypair -v -keystore ~/pairly-release.jks \
     -alias pairly -keyalg RSA -keysize 4096 -validity 10000 -dname "CN=Abhilesh Singh"
   ```

2. To build the signed app on your own PC too (to try it on your phone before a release), create
   `pairly-android/keystore.properties`; it's in `.gitignore`, so it is never committed:

   ```properties
   storeFile=/home/three/pairly-release.jks
   keyAlias=pairly
   ```

   The build takes the password from `PAIRLY_STORE_PASSWORD`.

3. **Back up** `~/pairly-release.jks` somewhere off this laptop, such as an encrypted USB stick
   or your password manager's file storage.

## 3. Install and log in to the GitHub CLI (once)

The release script uses GitHub's official command-line tool to check that everything is set up:

```sh
sudo pacman -S github-cli
gh auth login
```

In `gh auth login`, choose **GitHub.com**, then **SSH** (it finds the key you already added),
then **Login with a web browser**, and enter the code it shows.

### Create the update signing key (once, and keep it forever)

All three apps update themselves from GitHub releases. The Linux and Windows apps install an
update only if it carries a signature from **your** update key, so a tampered download can't
install anything. (Android checks the APK's own signature, made with the release key from
step 2.)

```sh
sudo pacman -S minisign
minisign -G -p ~/pairly-update.pub -s ~/pairly-update.key
```

It asks for a password: pick a strong one and keep it with the release key's. Then put the
**public** half in the repository (the apps carry it) and commit it:

```sh
cp ~/pairly-update.pub ~/work/pairly/keys/update.pub
```

Never commit `~/pairly-update.key`, and back it up with the release key. If you lose it, the
installed apps can't take updates any more until they're reinstalled by hand.

## 4. Give GitHub the signing keys (once)

GitHub keeps these as **secrets**: encrypted, never shown again (not even to you), hidden in
logs, and not available to other people's forks or pull requests. From the `pairly` folder:

```sh
base64 -w0 ~/pairly-release.jks | gh secret set ANDROID_RELEASE_KEY
gh secret set ANDROID_RELEASE_KEY_PASSWORD
base64 -w0 ~/pairly-update.key | gh secret set TAURI_SIGNING_PRIVATE_KEY
gh secret set TAURI_SIGNING_PRIVATE_KEY_PASSWORD
```

The two password commands ask for it; paste it and press Enter.

**What this means for safety:** anyone who gets into your GitHub account could publish a Pairly
that your users' apps accept as an update. So protect the account with a passkey or two-factor
authentication, and don't give others write access to the repository. In the workflow, only the
last job gets the keys; the jobs that compile Pairly and its libraries never do.

Then rehearse once: **Actions → Release → Run workflow** (or `gh workflow run release.yml`). It
builds and signs everything as a release does, but publishes nothing.

## 5. Release (every time)

Commit your work as usual (`git add`, `git commit`), then run **one command** from the
`pairly` folder:

```sh
scripts/release.sh            # next patch version, e.g. 0.1.0 -> 0.1.1
scripts/release.sh minor      # new features: 0.1.4 -> 0.2.0
scripts/release.sh major      # big changes: 0.9.2 -> 1.0.0
```

On your PC, it takes about a minute:

1. **Checks** that your work is committed, you're on `main` and up to date with GitHub, and
   GitHub has the signing keys.
2. **Bumps the version** everywhere:
   - the three Rust workspaces and their lock files;
   - the Android `versionName`, and `versionCode` + 1;
   - the PKGBUILD;
   - the software-centre metadata, with the release notes;
   - the Flatpak's list of Rust crates (`pairly-linux/flatpak/cargo-sources.json`).
3. **Commits** "Release vX.Y.Z", **tags** it, and **pushes** both.

If anything fails before the push, the version bump is undone and nothing leaves your PC.

Then GitHub, by itself:

1. **Runs the tests** and **builds** the Android, Linux, Flatpak and Windows apps, all at once.
2. **Signs** them, and checks each signature against the public keys in `keys/`.
3. **Publishes the release** "Pairly X.Y.Z" with every file attached.

Watch it under **Actions** on GitHub, or with `gh run watch`. If something fails, nothing is
published and GitHub emails you:

- **A hiccup** (a download that failed): open the run and choose **Re-run failed jobs**.
- **A real problem:** fix it, commit, and release the next version. The tag that failed stays,
  without a release.

`scripts/release.sh --dry-run` shows what the version bump would change, then puts everything
back. `scripts/release.sh 0.3.0` releases an exact version.

**Tip:** the release notes are your commit messages, so write them for people reading the
release page, e.g. "Choose which PC apps send notifications to the phone". To write them
yourself instead, commit `docs/release-notes/X.Y.Z.md` with one line starting with `- ` per
change before releasing.

## Optional extras

**AUR** (not open to new accounts at the moment). If you get an account later:
1. Add your SSH key there.
2. `git clone ssh://aur@aur.archlinux.org/pairly.git`.
3. Copy in `PKGBUILD` and `pairly.install` from the release, and run
   `makepkg --printsrcinfo > .SRCINFO` there.
4. Commit and push.

**Relay image (optional)**

Log in with a GitHub token that has the `write:packages` scope
(GitHub → Settings → Developer settings → Personal access tokens). Then:

```sh
docker login ghcr.io -u ABHILESH1412
cd pairly-core
docker build -f crates/pairly-relay/deploy/Dockerfile -t ghcr.io/abhilesh1412/pairly-relay:X.Y.Z .
docker push ghcr.io/abhilesh1412/pairly-relay:X.Y.Z
```

## Checks you can run yourself

Run each command from its own folder:

| Folder | Command |
|---|---|
| `pairly-core` and `pairly-linux` | `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` and `cargo deny check` |
| `pairly-android` | `./gradlew lintDebug` |

Then install the release APK on a phone, check that pairing, notifications and file sending
work, and `makepkg` the PKGBUILD once.
