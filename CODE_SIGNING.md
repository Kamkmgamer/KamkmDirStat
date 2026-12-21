# Code Signing Policy

## Windows

Free code signing provided by [SignPath.io](https://signpath.io/), certificate by [SignPath Foundation](https://signpath.org/).

### Roles & Responsibilities
- **Committers and Reviewers:** Project maintainers listed in the GitHub repository (`Kamkmgamer`).
- **Approvers:** Project maintainers (`Kamkmgamer`) who review and approve release builds before publishing.
- **Build & Signing:** Official Windows binaries (`KamkmDirStat.exe` and `KamkmDirStat-windows-x64-setup.exe`) are built exclusively via GitHub Actions from tagged commits and signed through SignPath.

### Privacy
KamkmDirStat does not transfer any user information to other networked systems unless explicitly requested by the user (for example, connecting to a user-specified SSH host or checking for updates).

## Linux & Release Integrity

- **GitHub Artifact Attestations:** Every release artifact includes SLSA build provenance attestations verifiable via `gh attestation verify`.
- **GPG Signatures:** `.deb` and `.rpm` packages and `SHA256SUMS.txt` are signed with the project GPG release key (`SHA256SUMS.txt.asc`).

---

## Maintainer Setup Checklist

### 1. Linux GPG Key (Optional, ~2 minutes)
1. Generate a key locally:
   ```bash
   gpg --full-generate-key
   ```
2. Export the armored private key:
   ```bash
   gpg --armor --export-secret-keys <KEY_ID>
   ```
3. In GitHub **Settings → Secrets and variables → Actions → Secrets**, add:
   - `GPG_PRIVATE_KEY`: the exported armored private key
   - `GPG_PASSPHRASE`: the key's passphrase (if set)
4. Publish your public key (`gpg --armor --export <KEY_ID>`) in the repository or release notes.

### 2. Windows SignPath Foundation (Free for OSS)
1. Apply at [signpath.org](https://signpath.org/) using this repository URL and linking to this `CODE_SIGNING.md` policy.
2. Once approved, create a project (`kamkmdirstat`) and signing policy (`release-signing`) in SignPath.
3. In GitHub **Settings → Secrets and variables → Actions**:
   - **Secret:** `SIGNPATH_API_TOKEN`
   - **Variables:** `SIGNPATH_ORGANIZATION_ID` (and optionally `SIGNPATH_PROJECT_SLUG` / `SIGNPATH_SIGNING_POLICY_SLUG` if different from defaults)
