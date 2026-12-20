using System.Diagnostics;
using System.Runtime.InteropServices;

var rid = RuntimeInformation.RuntimeIdentifier;
var name = OperatingSystem.IsWindows() ? "pockettsql-server.exe" : "pockettsql-server";
var binary = Path.Combine(AppContext.BaseDirectory, "native", rid, name);
if (!File.Exists(binary))
{
    Console.Error.WriteLine($"PocketTSQL does not include a server for {rid}.");
    return 1;
}
if (!OperatingSystem.IsWindows())
{
    var mode = File.GetUnixFileMode(binary);
    if (!mode.HasFlag(UnixFileMode.UserExecute))
        File.SetUnixFileMode(binary, mode | UnixFileMode.UserExecute);
}
var start = new ProcessStartInfo(binary) { UseShellExecute = false };
foreach (var arg in args) start.ArgumentList.Add(arg);
var server = Process.Start(start) ?? throw new InvalidOperationException("Cannot start PocketTSQL.");
// The foreground process group also delivers Ctrl+C to the native server.
Console.CancelKeyPress += (_, e) => e.Cancel = true;
AppDomain.CurrentDomain.ProcessExit += (_, _) =>
{
    if (!server.HasExited) server.Kill(true);
};
server.WaitForExit();
return server.ExitCode;
