using System;
using System.ComponentModel;
using System.Diagnostics;
using System.IO;
using System.Management;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using System.Windows.Forms;

internal static class AkortLauncher
{
    private const int DefaultPort = 50051;
    private const int NoError = 0;
    private const int BufferTooSmall = 122;
    private const int AddressFamilyIpv4 = 2;
    private const int TcpOwnerPidListeners = 3;

    [DllImport("iphlpapi.dll")]
    private static extern int GetExtendedTcpTable(
        IntPtr table, ref int size, bool order, int addressFamily, int tableClass, int reserved);

    [DllImport("shell32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern IntPtr CommandLineToArgvW(string commandLine, out int argc);

    [DllImport("kernel32.dll")]
    private static extern IntPtr LocalFree(IntPtr allocation);

    [STAThread]
    private static int Main(string[] args)
    {
        bool check = args.Length == 1 && args[0] == "--check";
        bool openThread = args.Length == 2 && args[0] == "--t3-thread";
        try
        {
            if (args.Length != 0 && !check && !openThread)
                throw new ArgumentException("Use Akort.exe [--check | --t3-thread <id>].");

            string baseDirectory = AppDomain.CurrentDomain.BaseDirectory;
            string bridge = Path.Combine(baseDirectory, "history.cjs");
            string root = Path.GetFullPath(Path.Combine(baseDirectory, "..", ".."));
            string portableBridge = Path.Combine(baseDirectory, "AkortBridge", "history.cjs");
            if (File.Exists(portableBridge))
            {
                bridge = portableBridge;
                root = baseDirectory;
            }
            string bin = Path.Combine(root, "target", "debug");
            string daemon = Path.Combine(bin, "akortd.exe");
            string desktop = Path.Combine(bin, "akort-desktop.exe");
            string local = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "Akort");
            string state = Setting("AKORT_STATE_DIR", Path.Combine(local, "state"));
            string workspace = Setting("AKORT_CHAT_WORKSPACE", Path.Combine(local, "workspace"));
            string tokenFile = Path.Combine(state, "session.token");
            int port = DefaultPort;
            string requestedPort = Environment.GetEnvironmentVariable("AKORT_PORT");
            if (!String.IsNullOrEmpty(requestedPort) &&
                (!Int32.TryParse(requestedPort, out port) || port < 1 || port > 65535))
                throw new ArgumentException("AKORT_PORT must be a TCP port from 1 to 65535.");

            if (!File.Exists(daemon) || (!check && (!File.Exists(desktop) || !File.Exists(bridge))))
                throw new FileNotFoundException("The Akort installation is incomplete. Check the daemon, desktop, and local history bridge.");

            using (var mutex = new Mutex(false, @"Local\Akort.Windows.Loopback." + port))
            {
                bool acquired;
                try { acquired = mutex.WaitOne(TimeSpan.FromSeconds(25)); }
                catch (AbandonedMutexException) { acquired = true; }
                if (!acquired)
                    throw new TimeoutException("Another Akort launch is still waiting for the daemon.");
                try
                {
                    EnsureDaemon(daemon, state, workspace, tokenFile, port);
                    if (!check)
                    {
                        using (Process.Start(new ProcessStartInfo
                        {
                            FileName = desktop,
                            Arguments = "--backend grpc://127.0.0.1:" + port
                                + " --token-file " + Quote(tokenFile)
                                + " --t3-history " + Quote(bridge)
                                + (openThread ? " --t3-thread " + Quote(args[1]) : ""),
                            WorkingDirectory = root,
                            UseShellExecute = false,
                            CreateNoWindow = true
                        })) { }
                    }
                }
                finally { mutex.ReleaseMutex(); }
            }
            return 0;
        }
        catch (Exception error)
        {
            if (!check)
                MessageBox.Show(error.Message, "Akort could not start", MessageBoxButtons.OK, MessageBoxIcon.Error);
            return 1;
        }
    }

    private static string Setting(string name, string fallback)
    {
        string value = Environment.GetEnvironmentVariable(name);
        return Path.GetFullPath(String.IsNullOrWhiteSpace(value) ? fallback : value);
    }

    private static void EnsureDaemon(string daemon, string state, string workspace, string tokenFile, int port)
    {
        int? listener = ListenerPid(port);
        if (listener.HasValue)
        {
            VerifyListener(listener.Value, daemon, state, port);
            if (!File.Exists(tokenFile))
                throw new InvalidOperationException("The running Akort daemon has no local session token.");
            return;
        }

        Directory.CreateDirectory(workspace);
        using (Process launched = Process.Start(new ProcessStartInfo
        {
            FileName = daemon,
            Arguments = "--state-dir " + Quote(state)
                + " --listen 127.0.0.1:" + port
                + " --local-chat-workspace " + Quote(workspace),
            WorkingDirectory = Path.GetDirectoryName(daemon),
            UseShellExecute = false,
            CreateNoWindow = true,
            RedirectStandardOutput = true
        }))
        {
            try
            {
                var ready = launched.StandardOutput.ReadLineAsync();
                if (!ready.Wait(TimeSpan.FromSeconds(20)))
                    throw new TimeoutException("The Akort daemon did not become ready within 20 seconds.");
                if (ready.Result == null || !ready.Result.StartsWith("akortd ready ", StringComparison.Ordinal)
                    || !ready.Result.EndsWith(" listen=127.0.0.1:" + port, StringComparison.Ordinal))
                    throw new InvalidOperationException("The Akort daemon did not report a ready loopback listener.");
                listener = ListenerPid(port);
                if (listener != launched.Id || !File.Exists(tokenFile))
                    throw new InvalidOperationException("The new daemon's listener or session token could not be verified.");
                VerifyListener(launched.Id, daemon, state, port);
            }
            catch
            {
                if (!launched.HasExited)
                    launched.Kill();
                throw;
            }
        }
    }

    private static void VerifyListener(int pid, string daemon, string state, int port)
    {
        using (var process = Process.GetProcessById(pid))
        {
            if (!SamePath(process.MainModule.FileName, daemon))
                throw new InvalidOperationException("The loopback port is occupied by a program outside this Akort installation.");

            using (var query = new ManagementObjectSearcher(
                "SELECT CommandLine FROM Win32_Process WHERE ProcessId = " + pid))
            using (var rows = query.Get())
            {
                foreach (ManagementObject row in rows)
                using (row)
                {
                    string line = row["CommandLine"] as string;
                    if (String.IsNullOrEmpty(line))
                        break;
                    int count;
                    IntPtr argv = CommandLineToArgvW(line, out count);
                    if (argv == IntPtr.Zero)
                        throw new Win32Exception(Marshal.GetLastWin32Error());
                    try
                    {
                        string effectiveState = null;
                        for (int i = 1; i + 1 < count; i++)
                            if (Marshal.PtrToStringUni(Marshal.ReadIntPtr(argv, i * IntPtr.Size)) == "--state-dir")
                                effectiveState = Marshal.PtrToStringUni(Marshal.ReadIntPtr(argv, ++i * IntPtr.Size));
                        if (effectiveState != null && SamePath(effectiveState, state)
                            && !process.HasExited && ListenerPid(port) == pid)
                            return;
                    }
                    finally { LocalFree(argv); }
                }
            }
            throw new InvalidOperationException("The loopback listener could not be verified for this Akort state directory.");
        }
    }

    private static bool SamePath(string left, string right)
    {
        return String.Equals(Path.GetFullPath(left).TrimEnd((char)92),
            Path.GetFullPath(right).TrimEnd((char)92), StringComparison.OrdinalIgnoreCase);
    }

    private static int? ListenerPid(int port)
    {
        int size = 0;
        GetExtendedTcpTable(IntPtr.Zero, ref size, false, AddressFamilyIpv4, TcpOwnerPidListeners, 0);
        for (int attempt = 0; attempt < 3; attempt++)
        {
            IntPtr rows = Marshal.AllocHGlobal(size);
            try
            {
                int result = GetExtendedTcpTable(rows, ref size, false, AddressFamilyIpv4, TcpOwnerPidListeners, 0);
                if (result == BufferTooSmall)
                    continue;
                if (result != NoError)
                    throw new Win32Exception(result);
                int count = Marshal.ReadInt32(rows);
                for (int index = 0; index < count; index++)
                {
                    int row = 4 + index * 24;
                    int rowPort = (Marshal.ReadByte(rows, row + 8) << 8) | Marshal.ReadByte(rows, row + 9);
                    if (rowPort == port && Marshal.ReadInt32(rows, row + 4) == 0x0100007F)
                        return Marshal.ReadInt32(rows, row + 20);
                }
                return null;
            }
            finally { Marshal.FreeHGlobal(rows); }
        }
        throw new InvalidOperationException("Windows TCP listener information changed too quickly to verify Akort.");
    }

    private static string Quote(string value)
    {
        var output = new StringBuilder("\"");
        int slashes = 0;
        foreach (char ch in value)
        {
            if (ch == '\\') { slashes++; continue; }
            if (ch == '"')
                output.Append('\\', slashes + 1);
            output.Append('\\', slashes);
            output.Append(ch);
            slashes = 0;
        }
        output.Append('\\', slashes * 2);
        return output.Append('"').ToString();
    }
}
