---
name: Bug report
about: Something does not sync, crashes, or behaves differently from the docs
labels: bug
---

**What happened**
A clear description of the problem.

**What you expected**

**How to reproduce**
1. Devices involved (how many, which operating systems, same machine or a network):
2. Commands run or buttons clicked:
3. What you saw (copy the output of `ronin-mesh status` and `ronin-mesh history --limit 30`):

**Versions**
- `ronin-mesh --version`:
- Operating system:
- Installed from: release zip / built from source (Rust version: `rustc --version`)

**Logs**
Run the daemon with `RONIN_MESH_LOG=debug ronin-mesh daemon` and paste the lines around the problem.
Remove file names you do not want to share.

**Security**
If this is a security problem, do not describe it here: open an issue asking a maintainer to contact you
privately (see SECURITY.md).
