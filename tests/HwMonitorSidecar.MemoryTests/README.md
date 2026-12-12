# Sidecar memory regression tests

A .NET 8 console regression suite, with no additional test framework or third-party test packages. A failure prints `FAIL` and returns exit code 1; success returns 0.

## Run

From the repository root, when dependencies have already been restored:

```powershell
dotnet run --project tests/HwMonitorSidecar.MemoryTests/HwMonitorSidecar.MemoryTests.csproj --no-restore -p:NuGetAudit=false
```

For the first run, restore the new project first (the existing sidecar's LibreHardwareMonitorLib dependency is still required):

```powershell
dotnet restore tests/HwMonitorSidecar.MemoryTests/HwMonitorSidecar.MemoryTests.csproj --ignore-failed-sources -p:NuGetAudit=false
dotnet run --project tests/HwMonitorSidecar.MemoryTests/HwMonitorSidecar.MemoryTests.csproj --no-restore -p:NuGetAudit=false
```

The project reference builds the real sidecar assembly. Do not run this command concurrently with another build/publish of that sidecar, because they share its build intermediates.

## Safety and approach

- Loads the compiled sidecar assembly and binds private `UpdateAndCollect` and `DrainStandardErrorAsync` with reflection. No copied production implementations or source-string assertions.
- Never invokes the sidecar entry point, `Computer.Open`, `EnsureRunning`, `StopSession`, real hardware device classes, or any child process. Does not bind an HTTP port or write logs/settings.
- Uses the real internal LHM `Sensor` through its public five-argument constructor and reflected `Value` setter. A minimal `Hardware` subclass overrides only its hardware type, update, and children; sensors are registered with the inherited protected `ActivateSensor` method. Settings reads return the supplied default, and writes are ignored.
- Checks that the sidecar's computer and PresentMon process fields remain null. PresentMon and logging are also disabled in this test process's environment as a second safeguard.

## Coverage

- Existing non-empty history is cleared while current value, minimum, maximum, and collected output are preserved.
- History remains empty across 512 further hardware updates (four real sensor assignments per update); live values and extrema still change.
- Null-valued sensors are disabled too, without adding null entries to output.
- Sensors activated inside the first and later hardware updates are disabled in that same collection pass, including a newly activated null-valued sensor.
- Three hardware levels are updated/collected recursively, including a leaf sensor activated during update.
- HDD, NVIDIA/AMD/Intel GPU, SATA SSD, and NVMe SSD skip paths still disable both valued and null sensors, preserve cached readings, and traverse child hardware. Timestamp caches are seeded to force skips deterministically without sleeps.
- The actual private refresh/cache (400ms), GPU (1s), SSD (5s), and HDD (zero) intervals are asserted unchanged.
- An on-demand, newline-free stream supplies 64 MiB + 123 bytes without holding its contents. The drain must reach EOF, close the owned stream, request at most 4096 bytes per read, and allocate at most 8 MiB of managed memory after warmup. Allocation is measured across async threads with `GC.GetTotalAllocatedBytes`, not process working set.
- Empty input, injected `IOException`, an already closed base stream, and an already disposed reader all complete and close cleanly; expected failures produce no stderr output.
- Two gated asynchronous drains must overlap. Completing one may not consume, complete, or close the other; both independently reach EOF with distinct lengths.

Upstream API references: [Hardware](https://raw.githubusercontent.com/LibreHardwareMonitor/LibreHardwareMonitor/v0.9.6/LibreHardwareMonitorLib/Hardware/Hardware.cs), [ISensor](https://raw.githubusercontent.com/LibreHardwareMonitor/LibreHardwareMonitor/v0.9.6/LibreHardwareMonitorLib/Hardware/ISensor.cs), [Sensor](https://raw.githubusercontent.com/LibreHardwareMonitor/LibreHardwareMonitor/v0.9.6/LibreHardwareMonitorLib/Hardware/Sensor.cs), and [ISettings](https://raw.githubusercontent.com/LibreHardwareMonitor/LibreHardwareMonitor/v0.9.6/LibreHardwareMonitorLib/Hardware/ISettings.cs).
