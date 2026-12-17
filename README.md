# Disklexia

Disklexia monitors disk activity on Windows 11 (x64). It shows read and write speeds for the selected physical drive and warns when write volume exceeds a threshold.

For comparison, it shows system-wide outbound network traffic and each process's total writes across all destinations, not just the selected drive. Disklexia keeps up to 24 hours of measurements in memory.

To see the write I/O breakdown, click the arrow next to a process's PID, or select the row and press **Right Arrow**.

Use **Reset…** to clear all I/O history, just disk reads, disk writes or network sends, or the I/O history of the selected process. Closing the menu or choosing **No** leaves the history unchanged. Each reset clears the 10-minute, hourly and daily totals in that scope. Collection continues without a restart; a dash appears until the first new measured interval. The selected drive, process filter, expanded rows for remaining processes, and counters since launch are unchanged. Resetting disk write history restarts the measurements used for disk write warnings without changing their thresholds.

Both English and Russian are built in. Disklexia starts in Russian if Windows uses Russian as its display language, and in English otherwise. Use **Language** to switch for the current session or return to **System default**. No preference is saved.

## Build

On Windows 11 x64, install Rust 1.88 or newer with the `x86_64-pc-windows-msvc` toolchain and Visual Studio Build Tools with the **Desktop development with C++** workload (MSVC and the Windows SDK).

From the repository root, build the release executable:

```powershell
cargo build --release --locked
```

The default output is `target\release\disklexia.exe`. If Cargo uses a custom target directory, look in its `release` folder instead.

## Test

Run the default test suite from the repository root:

```powershell
cargo test --locked
```

The default suite skips live checks that need the Windows `PhysicalDisk` and `Process V2` performance counters or access to the Service Control Manager. To run only those checks:

```powershell
cargo test --locked -- --ignored
```
