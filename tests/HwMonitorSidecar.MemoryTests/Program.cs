using System.Collections;
using System.Reflection;
using System.Text;
using LibreHardwareMonitor.Hardware;

namespace HwMonitorSidecar.MemoryTests;

internal static class Program
{
    private const long MiB = 1024 * 1024;
    private static readonly TimeSpan TestTimeout = TimeSpan.FromSeconds(30);

    private static async Task<int> Main()
    {
        // Only this test process is affected. Never invoke the sidecar entry point,
        // Computer.Open(), EnsureRunning(), StopSession(), or real device classes.
        Environment.SetEnvironmentVariable("HWDASH_DISABLE_PRESENTMON", "1");
        Environment.SetEnvironmentVariable("HWDASH_SIDECAR_LOG", "0");

        var tests = new List<(string Name, Func<Task> Run)>();
        AddSync("existing history is cleared without changing Value/Min/Max", HistoryPreservesReadings);
        AddSync("512 subsequent updates never append sensor history", RepeatedUpdatesDoNotAppend);
        AddSync("null-valued sensors also have history disabled", NullSensorIsDisabled);
        AddSync("sensors activated during first/later Update are disabled immediately", NewlyActivatedSensorsAreDisabled);
        AddSync("recursive SubHardware updates disable history at every level", DescendantsAreDisabled);
        AddSync("400ms refresh/cache, GPU 1s, SSD 5s and HDD zero intervals are unchanged", IntervalsAreUnchanged);

        foreach (var (label, type, prefix, timestampField) in new[]
        {
            ("HDD", HardwareType.Storage, "hdd", ""),
            ("NVIDIA GPU", HardwareType.GpuNvidia, "gpu-nvidia", "_gpuLastUpdate"),
            ("AMD GPU", HardwareType.GpuAmd, "gpu-amd", "_gpuLastUpdate"),
            ("Intel GPU", HardwareType.GpuIntel, "gpu-intel", "_gpuLastUpdate"),
            ("SATA SSD", HardwareType.Storage, "ssd", "_storageLastUpdate"),
            ("NVMe SSD", HardwareType.Storage, "nvme", "_storageLastUpdate"),
        })
        {
            AddSync($"{label}: skipped Update still disables valued/null sensors and recurses",
                () => SkippedUpdateStillDisables(type, prefix, timestampField));
        }

        tests.Add(("stderr: >=64 MiB without newlines is drained with bounded allocations", LargeStderrIsBounded));
        tests.Add(("stderr: empty stream reaches EOF and is closed", EmptyStderrIsClosed));
        tests.Add(("stderr: IOException completes silently and closes the stream", IoFailureCompletesSilently));
        tests.Add(("stderr: already closed base stream completes silently", ClosedStreamCompletesSilently));
        tests.Add(("stderr: already disposed reader completes silently", ClosedReaderCompletesSilently));
        tests.Add(("stderr: two overlapping drains consume only their own streams", ConcurrentDrainsAreIndependent));

        var failed = 0;
        Console.WriteLine("Testing the referenced sidecar assembly; no sidecar/PresentMon/hardware process is started.");
        foreach (var test in tests)
        {
            try
            {
                Production.ResetCollectionState();
                Production.AssertNoRuntimeWasStarted();
                await test.Run().WaitAsync(TestTimeout).ConfigureAwait(false);
                Production.AssertNoRuntimeWasStarted();
                Console.WriteLine($"PASS {test.Name}");
            }
            catch (Exception ex)
            {
                failed++;
                Console.Error.WriteLine($"FAIL {test.Name}\n{ex}");
            }
        }

        Console.WriteLine($"{tests.Count - failed}/{tests.Count} tests passed.");
        return failed == 0 ? 0 : 1;

        void AddSync(string name, Action test) => tests.Add((name, () =>
        {
            test();
            return Task.CompletedTask;
        }));
    }

    private static void HistoryPreservesReadings()
    {
        var hardware = FakeHardware.Create("existing", HardwareType.Cpu);
        var sensor = Production.CreateSensor(hardware, "existing-value", 0);
        hardware.Add(sensor);
        SeedHistory(sensor);
        var expected = (sensor.Value, sensor.Min, sensor.Max);

        var raw = Collect(hardware);

        AssertDisabled(sensor);
        Equal(expected, (sensor.Value, sensor.Min, sensor.Max), "Clearing history changed current/min/max readings.");
        Equal(1, hardware.UpdateCalls, "The ordinary hardware update was skipped.");
        Equal(1, raw.Count, "The current sensor reading was not collected exactly once.");
        Equal(expected.Value!.Value, raw.Values.Single(), "The collected reading changed.");
    }

    private static void RepeatedUpdatesDoNotAppend()
    {
        var hardware = FakeHardware.Create("repeated", HardwareType.Cpu);
        var sensor = Production.CreateSensor(hardware, "changing", 0);
        hardware.Add(sensor);
        SeedHistory(sensor);
        Collect(hardware);
        AssertDisabled(sensor);
        var initialMax = sensor.Max;
        hardware.OnUpdate = hw =>
        {
            // Four assignments would append one averaged history sample in real LHM.
            for (var i = 0; i < 4; i++)
                Production.SetValue(sensor, 1000 + hw.UpdateCalls * 4 + i);
        };

        for (var round = 0; round < 512; round++)
        {
            var raw = Collect(hardware);
            AssertDisabled(sensor);
            Equal((float)(1000 + hardware.UpdateCalls * 4 + 3), sensor.Value!.Value,
                $"Current value stopped updating in round {round}.");
            Equal(sensor.Value.Value, raw.Values.Single(), $"Stale collected value in round {round}.");
        }

        Equal(513, hardware.UpdateCalls, "Disabling history must not reduce update frequency.");
        Check(sensor.Max > initialMax, "Min/max tracking was disabled together with sample history.");
        Equal(sensor.Value, sensor.Max, "Maximum no longer follows the increasing live readings.");
    }

    private static void NullSensorIsDisabled()
    {
        var hardware = FakeHardware.Create("null", HardwareType.Cpu);
        var sensor = Production.CreateSensor(hardware, "null-value", 0);
        hardware.Add(sensor);
        SeedHistory(sensor);
        Production.SetValue(sensor, null);
        var extrema = (sensor.Min, sensor.Max);
        Check(sensor.Values.Any(), "Fixture must contain history even when its current value is null.");

        var raw = Collect(hardware);

        AssertDisabled(sensor);
        Equal<float?>(null, sensor.Value, "A null current reading was changed.");
        Equal(extrema, (sensor.Min, sensor.Max), "Null-sensor extrema were changed.");
        Equal(0, raw.Count, "Null readings must remain omitted from collected output.");
    }

    private static void NewlyActivatedSensorsAreDisabled()
    {
        var hardware = FakeHardware.Create("activation", HardwareType.Cpu);
        var first = Production.CreateSensor(hardware, "first-update", 0);
        var laterNull = Production.CreateSensor(hardware, "third-update-null", 1);
        SeedHistory(first);
        SeedHistory(laterNull);
        Production.SetValue(laterNull, null);
        hardware.OnUpdate = hw =>
        {
            if (hw.UpdateCalls == 1) hw.Add(first);
            if (hw.UpdateCalls == 3) hw.Add(laterNull);
        };
        Equal(0, hardware.Sensors.Length, "Activation fixture must start with no active sensors.");

        Collect(hardware);
        AssertDisabled(first);
        Collect(hardware);
        var raw = Collect(hardware);

        Equal(2, hardware.Sensors.Length, "Later Update did not activate the null sensor.");
        AssertDisabled(first);
        AssertDisabled(laterNull);
        Equal(1, raw.Count, "The newly activated null sensor must not create a reading.");
    }

    private static void DescendantsAreDisabled()
    {
        var root = FakeHardware.Create("root", HardwareType.Motherboard);
        var child = FakeHardware.Create("child", HardwareType.Memory);
        var leaf = FakeHardware.Create("leaf", HardwareType.Cpu);
        root.Children = new IHardware[] { child };
        child.Children = new IHardware[] { leaf };
        var rootSensor = Production.CreateSensor(root, "root-value", 0);
        var childSensor = Production.CreateSensor(child, "child-null", 0);
        var leafSensor = Production.CreateSensor(leaf, "leaf-activated", 0);
        foreach (var sensor in new[] { rootSensor, childSensor, leafSensor }) SeedHistory(sensor);
        Production.SetValue(childSensor, null);
        root.Add(rootSensor);
        child.Add(childSensor);
        leaf.OnUpdate = hw => hw.Add(leafSensor);

        var raw = Collect(root);

        foreach (var sensor in new[] { rootSensor, childSensor, leafSensor }) AssertDisabled(sensor);
        foreach (var hw in new[] { root, child, leaf })
            Equal(1, hw.UpdateCalls, $"Recursive update was missed for {hw.Name}.");
        Equal(2, raw.Count, "Recursive collection lost a live reading or included a null reading.");
    }

    private static void SkippedUpdateStillDisables(HardwareType type, string prefix, string timestampField)
    {
        var hardware = FakeHardware.Create("skipped", type, prefix);
        var sensor = Production.CreateSensor(hardware, "cached-value", 0);
        var nullSensor = Production.CreateSensor(hardware, "cached-null", 1);
        SeedHistory(sensor);
        SeedHistory(nullSensor);
        Production.SetValue(nullSensor, null);
        hardware.Add(sensor);
        hardware.Add(nullSensor);
        hardware.OnUpdate = _ => throw new InvalidOperationException("A throttled hardware Update was unexpectedly called.");
        if (timestampField.Length != 0)
        {
            // Deterministic skip: do not depend on a slow CI runner staying inside 1s.
            Production.TimestampCache(timestampField)[hardware.Identifier.ToString()] = DateTime.MaxValue;
        }

        var child = FakeHardware.Create("skipped-child", HardwareType.Cpu);
        var childSensor = Production.CreateSensor(child, "child-value", 0);
        SeedHistory(childSensor);
        child.Add(childSensor);
        hardware.Children = new IHardware[] { child };
        var expected = (sensor.Value, sensor.Min, sensor.Max);

        var raw = Collect(hardware);

        Equal(0, hardware.UpdateCalls, "A skipped parent hardware was updated.");
        Equal(1, child.UpdateCalls, "Skipping a parent must not suppress SubHardware traversal.");
        foreach (var item in new[] { sensor, nullSensor, childSensor }) AssertDisabled(item);
        Equal(expected, (sensor.Value, sensor.Min, sensor.Max), "The cached current/min/max readings changed.");
        Equal(2, raw.Count, "Skipped-hardware cached values were lost or null values were included.");
        IntervalsAreUnchanged();
    }

    private static void IntervalsAreUnchanged()
    {
        foreach (var (name, expected) in new[]
        {
            ("CacheTtl", TimeSpan.FromMilliseconds(400)),
            ("RefreshInterval", TimeSpan.FromMilliseconds(400)),
            ("GpuRefreshInterval", TimeSpan.FromSeconds(1)),
            ("SsdRefreshInterval", TimeSpan.FromSeconds(5)),
            ("HddRefreshInterval", TimeSpan.Zero),
        })
        {
            Equal(expected, Production.Interval(name), $"Production interval {name} changed.");
        }
    }

    private static async Task LargeStderrIsBounded()
    {
        // Warm up reflection, async machinery, and ArrayPool before measuring.
        using (var warmup = new GeneratedByteStream(8192, (byte)'w'))
        using (var reader = NewReader(warmup))
            await Production.Drain(reader).ConfigureAwait(false);

        const long length = 64 * MiB + 123;
        const long allocationBudget = 8 * MiB;
        using var stream = new GeneratedByteStream(length, (byte)'x');
        using var stderr = NewReader(stream);
        var before = GC.GetTotalAllocatedBytes(precise: true);
        await Production.Drain(stderr).ConfigureAwait(false);
        var allocated = GC.GetTotalAllocatedBytes(precise: true) - before;

        AssertFullyDrained(stream, length);
        // This counts managed allocation across async threads, NOT process working
        // set. A ReadToEnd[Async] regression allocates far more than this budget.
        Check(allocated <= allocationBudget,
            $"Draining {length:N0} bytes allocated {allocated:N0} managed bytes; budget is {allocationBudget:N0}.");
        Console.WriteLine($"  stderr stress: {stream.BytesRead:N0} bytes; largest read buffer {stream.MaxReadRequest}; allocated {allocated:N0} bytes.");
    }

    private static async Task EmptyStderrIsClosed()
    {
        using var stream = new GeneratedByteStream(0, (byte)'e');
        using var reader = NewReader(stream);
        await Production.Drain(reader).ConfigureAwait(false);
        AssertFullyDrained(stream, 0);
    }

    private static async Task IoFailureCompletesSilently()
    {
        using var stream = new GeneratedByteStream(16384, (byte)'i', throwAfterBytes: 8192);
        using var reader = NewReader(stream);
        await ExpectSilentCompletion(() => Production.Drain(reader)).ConfigureAwait(false);
        Check(stream.InjectedIoFailure, "The IOException fixture was not actually exercised.");
        Equal(8192L, stream.BytesRead, "The failure fixture did not read the expected prefix.");
        Check(!stream.SawEof, "An injected read failure must not be mistaken for EOF.");
        Check(stream.IsDisposed, "The failed stderr stream was not closed.");
    }

    private static async Task ClosedStreamCompletesSilently()
    {
        using var stream = new GeneratedByteStream(8192, (byte)'c');
        using var reader = NewReader(stream);
        stream.Dispose();
        await ExpectSilentCompletion(() => Production.Drain(reader)).ConfigureAwait(false);
        Check(stream.IsDisposed, "The already closed stream was reopened.");
        Equal(0L, stream.BytesRead, "Bytes were consumed from an already closed stream.");
    }

    private static async Task ClosedReaderCompletesSilently()
    {
        using var stream = new GeneratedByteStream(8192, (byte)'r');
        using var reader = NewReader(stream);
        reader.Dispose();
        await ExpectSilentCompletion(() => Production.Drain(reader)).ConfigureAwait(false);
        Check(stream.IsDisposed, "Disposing stderr must close its base stream.");
        Equal(0L, stream.BytesRead, "Bytes were consumed after reader disposal.");
    }

    private static async Task ConcurrentDrainsAreIndependent()
    {
        using var first = new GeneratedByteStream(2 * MiB + 17, (byte)'a', gateFirstRead: true);
        using var second = new GeneratedByteStream(3 * MiB + 31, (byte)'b', gateFirstRead: true);
        using var firstReader = NewReader(first);
        using var secondReader = NewReader(second);
        Task firstDrain = Production.Drain(firstReader);
        Task secondDrain = Production.Drain(secondReader);
        try
        {
            await Task.WhenAll(first.ReadStarted, second.ReadStarted).WaitAsync(TestTimeout).ConfigureAwait(false);
            Check(!firstDrain.IsCompleted && !secondDrain.IsCompleted, "The two drains must genuinely overlap.");
            first.ReleaseRead();
            await firstDrain.WaitAsync(TestTimeout).ConfigureAwait(false);
            AssertFullyDrained(first, 2 * MiB + 17);
            Check(!secondDrain.IsCompleted && !second.IsDisposed && second.BytesRead == 0,
                "Completing one drain consumed, closed, or completed the other stream.");
            second.ReleaseRead();
            await secondDrain.WaitAsync(TestTimeout).ConfigureAwait(false);
            AssertFullyDrained(second, 3 * MiB + 31);
        }
        finally
        {
            first.ReleaseRead();
            second.ReleaseRead();
            await Task.WhenAll(firstDrain, secondDrain).WaitAsync(TestTimeout).ConfigureAwait(false);
        }
    }

    private static async Task ExpectSilentCompletion(Func<Task> action)
    {
        var previous = Console.Error;
        using var captured = new StringWriter();
        try
        {
            Console.SetError(captured);
            await action().ConfigureAwait(false);
        }
        finally
        {
            Console.SetError(previous);
        }
        Equal("", captured.ToString(), "Expected stream shutdown should not produce error output.");
    }

    private static StreamReader NewReader(Stream stream) =>
        new(stream, Encoding.UTF8, detectEncodingFromByteOrderMarks: false, bufferSize: 1024, leaveOpen: false);

    private static void AssertFullyDrained(GeneratedByteStream stream, long expectedBytes)
    {
        Equal(expectedBytes, stream.BytesRead, "stderr was truncated or drained from a different source.");
        Check(stream.SawEof, "stderr was not read all the way to EOF.");
        Check(stream.IsDisposed, "Disposing the owned reader must close the stderr stream.");
        Check(stream.MaxReadRequest is > 0 and <= 4096,
            $"The drain requested a {stream.MaxReadRequest}-byte buffer instead of at most 4096 bytes.");
        Check(stream.MaxBytesReturned <= 4096, "The generator returned an unexpectedly large block.");
    }

    private static Dictionary<string, float> Collect(IHardware hardware)
    {
        var raw = new Dictionary<string, float>();
        Production.UpdateAndCollect(hardware, raw);
        return raw;
    }

    private static void SeedHistory(ISensor sensor)
    {
        Check(sensor.ValuesTimeWindow != TimeSpan.Zero, "Real Sensor must start with history enabled.");
        foreach (var value in new[] { 18f, 7f, 90f, 42f, 23f, 30f, 40f, 50f })
            Production.SetValue(sensor, value);
        Check(sensor.Values.Any(), "Fixture failed to populate real LHM sample history.");
    }

    private static void AssertDisabled(ISensor sensor)
    {
        Equal(TimeSpan.Zero, sensor.ValuesTimeWindow, $"History is still enabled for {sensor.Name}.");
        Check(!sensor.Values.Any(), $"History was not cleared for {sensor.Name}.");
    }

    private static void Check(bool condition, string message)
    {
        if (!condition) throw new InvalidOperationException(message);
    }

    private static void Equal<T>(T expected, T actual, string message)
    {
        Check(EqualityComparer<T>.Default.Equals(expected, actual), $"{message} Expected: {expected}; actual: {actual}.");
    }

    private static class Production
    {
        private const BindingFlags PrivateStatic = BindingFlags.NonPublic | BindingFlags.Static;
        private static readonly Assembly Sidecar = Assembly.Load("hwdash-sidecar");
        private static readonly Type SidecarProgram = Sidecar.GetType("HwMonitorSidecar.Program", throwOnError: true)!;
        private static readonly Type PresentMon = Sidecar.GetType("HwMonitorSidecar.PresentMonBridge", throwOnError: true)!;
        private static readonly Type SensorType = typeof(ISensor).Assembly.GetType("LibreHardwareMonitor.Hardware.Sensor", throwOnError: true)!;
        private static readonly ConstructorInfo SensorConstructor = SensorType.GetConstructor(new[]
        {
            typeof(string), typeof(int), typeof(LibreHardwareMonitor.Hardware.SensorType), typeof(Hardware), typeof(ISettings),
        }) ?? throw new MissingMethodException("Real LHM Sensor(string,int,SensorType,Hardware,ISettings) was not found.");
        private static readonly PropertyInfo ValueProperty = SensorType.GetProperty("Value")!;
        private static readonly Lazy<Action<IHardware, Dictionary<string, float>>> Collector = new(() =>
            RequiredMethod(SidecarProgram, "UpdateAndCollect", typeof(IHardware), typeof(Dictionary<string, float>))
                .CreateDelegate<Action<IHardware, Dictionary<string, float>>>());
        private static readonly Lazy<Func<StreamReader, Task>> Drainer = new(() =>
            RequiredMethod(PresentMon, "DrainStandardErrorAsync", typeof(StreamReader))
                .CreateDelegate<Func<StreamReader, Task>>());

        public static void UpdateAndCollect(IHardware hardware, Dictionary<string, float> raw) => Collector.Value(hardware, raw);
        public static Task Drain(StreamReader reader) => Drainer.Value(reader);
        public static ISensor CreateSensor(Hardware hardware, string name, int index) =>
            (ISensor)SensorConstructor.Invoke(new object[] { name, index, LibreHardwareMonitor.Hardware.SensorType.Temperature, hardware, EmptySettings.Instance });
        public static void SetValue(ISensor sensor, float? value) => ValueProperty.SetValue(sensor, value);
        public static TimeSpan Interval(string name) => (TimeSpan)RequiredField(SidecarProgram, name).GetValue(null)!;
        public static Dictionary<string, DateTime> TimestampCache(string name) =>
            (Dictionary<string, DateTime>)RequiredField(SidecarProgram, name).GetValue(null)!;

        public static void ResetCollectionState()
        {
            foreach (var name in new[] { "_hddLastUpdate", "_storageLastUpdate", "_gpuLastUpdate", "_hardwareKeyCaches" })
                ((IDictionary)RequiredField(SidecarProgram, name).GetValue(null)!).Clear();
        }

        public static void AssertNoRuntimeWasStarted()
        {
            Check(RequiredField(SidecarProgram, "_computer").GetValue(null) is null, "Tests must not create/open a real Computer.");
            Check(RequiredField(PresentMon, "_proc").GetValue(null) is null, "Tests must not start a PresentMon process.");
        }

        private static MethodInfo RequiredMethod(Type type, string name, params Type[] parameters) =>
            type.GetMethod(name, PrivateStatic, binder: null, types: parameters, modifiers: null)
            ?? throw new MissingMethodException(type.FullName, name);
        private static FieldInfo RequiredField(Type type, string name) =>
            type.GetField(name, PrivateStatic) ?? throw new MissingFieldException(type.FullName, name);
    }

    private sealed class EmptySettings : ISettings
    {
        public static EmptySettings Instance { get; } = new();
        public bool Contains(string name) => false;
        public string GetValue(string name, string value) => value;
        public void SetValue(string name, string value) { }
        public void Remove(string name) { }
    }

    private sealed class FakeHardware : Hardware
    {
        private readonly HardwareType _type;
        public int UpdateCalls { get; private set; }
        public Action<FakeHardware>? OnUpdate { get; set; }
        public IHardware[] Children { get; set; } = Array.Empty<IHardware>();
        public override HardwareType HardwareType => _type;
        public override IHardware[] SubHardware => Children;

        private FakeHardware(string name, HardwareType type, string prefix)
            : base(name, new Identifier(prefix, name), EmptySettings.Instance) => _type = type;

        public static FakeHardware Create(string name, HardwareType type, string prefix = "memory-tests") => new(name, type, prefix);
        public void Add(ISensor sensor) => ActivateSensor(sensor);
        public override void Update()
        {
            UpdateCalls++;
            OnUpdate?.Invoke(this);
        }
    }

    // Generates arbitrary finite stderr without retaining its contents or allocating
    // per read. Neither ReadToEnd nor a giant input byte[] is used by the fixture.
    private sealed class GeneratedByteStream : Stream
    {
        private readonly long _length;
        private readonly byte _fill;
        private readonly long? _throwAfterBytes;
        private readonly TaskCompletionSource<bool>? _readStarted;
        private readonly TaskCompletionSource<bool>? _readReleased;
        private bool _gateEntered;

        public GeneratedByteStream(long length, byte fill, long? throwAfterBytes = null, bool gateFirstRead = false)
        {
            _length = length;
            _fill = fill;
            _throwAfterBytes = throwAfterBytes;
            if (gateFirstRead)
            {
                _readStarted = new(TaskCreationOptions.RunContinuationsAsynchronously);
                _readReleased = new(TaskCreationOptions.RunContinuationsAsynchronously);
            }
        }

        public long BytesRead { get; private set; }
        public int MaxReadRequest { get; private set; }
        public int MaxBytesReturned { get; private set; }
        public bool SawEof { get; private set; }
        public bool IsDisposed { get; private set; }
        public bool InjectedIoFailure { get; private set; }
        public Task ReadStarted => _readStarted?.Task ?? Task.CompletedTask;
        public void ReleaseRead() => _readReleased?.TrySetResult(true);
        public override bool CanRead => !IsDisposed;
        public override bool CanSeek => false;
        public override bool CanWrite => false;
        public override long Length => throw new NotSupportedException();
        public override long Position { get => throw new NotSupportedException(); set => throw new NotSupportedException(); }
        public override int Read(byte[] buffer, int offset, int count) => ReadCore(buffer.AsSpan(offset, count));
        public override int Read(Span<byte> buffer) => ReadCore(buffer);

        public override Task<int> ReadAsync(byte[] buffer, int offset, int count, CancellationToken cancellationToken) =>
            ReadAsync(buffer.AsMemory(offset, count), cancellationToken).AsTask();

        public override ValueTask<int> ReadAsync(Memory<byte> buffer, CancellationToken cancellationToken = default)
        {
            cancellationToken.ThrowIfCancellationRequested();
            if (_readReleased is not null && !_gateEntered)
            {
                _gateEntered = true;
                _readStarted!.TrySetResult(true);
                return new ValueTask<int>(ReadAfterRelease(buffer, cancellationToken));
            }
            return ValueTask.FromResult(ReadCore(buffer.Span));
        }

        private async Task<int> ReadAfterRelease(Memory<byte> buffer, CancellationToken cancellationToken)
        {
            await _readReleased!.Task.WaitAsync(cancellationToken).ConfigureAwait(false);
            return ReadCore(buffer.Span);
        }

        private int ReadCore(Span<byte> buffer)
        {
            ObjectDisposedException.ThrowIf(IsDisposed, this);
            MaxReadRequest = Math.Max(MaxReadRequest, buffer.Length);
            if (_throwAfterBytes is { } stop && BytesRead >= stop)
            {
                InjectedIoFailure = true;
                throw new IOException("Injected test-only stderr read failure.");
            }
            if (BytesRead == _length)
            {
                SawEof = true;
                return 0;
            }
            var count = (int)Math.Min(Math.Min(buffer.Length, 4096), _length - BytesRead);
            buffer[..count].Fill(_fill); // All fixtures contain no newline characters.
            BytesRead += count;
            MaxBytesReturned = Math.Max(MaxBytesReturned, count);
            return count;
        }

        protected override void Dispose(bool disposing)
        {
            IsDisposed = true;
            ReleaseRead();
            base.Dispose(disposing);
        }
        public override void Flush() => throw new NotSupportedException();
        public override long Seek(long offset, SeekOrigin origin) => throw new NotSupportedException();
        public override void SetLength(long value) => throw new NotSupportedException();
        public override void Write(byte[] buffer, int offset, int count) => throw new NotSupportedException();
    }
}
