# TopVNC Microphone for Windows

A driver that adds one microphone, **TopVNC Microphone**. TopVNC plays the viewers' microphones into it. Scope, decisions and status are in [spec 031](../../specs/031-virtual-microphone/spec.md).

**It is not signed and has not been loaded on any computer yet.** Do not install it on a computer you use.

| Path | Purpose |
| --- | --- |
| `src/driver.cpp` | The driver: one PortCls WaveRT capture endpoint |
| `src/interface.h` | How TopVNC finds the driver and writes samples; `src/virtual_microphone.rs` is the other side |
| `src/sample_ring.h`, `src/capture_clock.h` | Buffering and timing, without Windows types |
| `tests/tests.cpp` | Tests of those two, run by every build |
| `build.ps1` | Tests, compiles and packages |
| `test-install.ps1` | Installs or removes the package in a test VM |

## Build

```powershell
pwsh drivers/windows-microphone/build.ps1
```

This needs Visual Studio 2022 with C++ and the Windows 10.0.26100 SDK. The first build downloads Microsoft's driver kit (110 MB) into the ignored `build` folder and checks its hash. Nothing is installed. `-Analyze` adds Microsoft's code analysis.

## Test in a VM

1. Make a Windows 11 x64 VM with Secure Boot off, and take a checkpoint.
2. In the VM, as administrator, run `bcdedit /set testsigning on`, then restart it.
3. Copy `build\package`, `build\devcon.exe` and `test-install.ps1` into one folder in the VM.
4. Optionally run `verifier /standard /driver topvnc-microphone.sys` and restart, so that Windows checks the driver strictly.
5. Run `test-install.ps1` as administrator.
6. Build the recording test with `cargo test --bin topvnc --no-run`. Copy the program it names to the VM, and run it there with `what_is_written_is_recorded --ignored --nocapture`.
7. Run `test-install.ps1 -Remove`.

## License

`src/driver.cpp` is derived in part from Microsoft's [Simple Audio Sample](https://github.com/microsoft/Windows-driver-samples/tree/main/audio/simpleaudiosample), under the [MS-PL](LICENSE-MS-PL.txt). The MS-PL requires that source of this file is distributed under the same license.
