# Security policy

## Threat model

`vfio-user-hda` runs on the host and is driven by a guest that may be malicious. The
guest controls every register value, DMA address, buffer length and buffer
descriptor list the device processes. A guest must not be able to:

- read or write host memory outside the guest RAM regions the VMM mapped into the
  device;
- crash, hang or stall the `vfio-user-hda` process;
- exhaust host memory through the device.

The VMM side of the vfio-user socket, and the paths given on the command line
(`--socket`, `--dump`, `--input`), are trusted.

## Reporting a vulnerability

Please report it privately through GitHub's
[security advisories](https://github.com/gdraganic/vfio-user-hda/security/advisories/new)
for this repository, not in a public issue. Include the version or commit, a
description of the problem and, if you can, a reproduction (for example a sequence
of register writes).

You can expect an acknowledgement within a week. Fixes are released as soon as
practical, and the report is credited unless you prefer otherwise.

## Supported versions

Only the latest release receives security fixes.
