// Build with: swiftc -O tools/shw-touch.swift -o ~/.local/bin/shw-touch
// Run from the Mac terminal that will display the remote image.
import AppKit
import Darwin

func fail(_ message: String) -> Never {
    FileHandle.standardError.write(Data(("shw-touch: " + message + "\n").utf8))
    exit(1)
}

// AppKit gives additive changes over a gesture. Send only the difference
// from the cumulative scale already delivered. Keep sub-step motion.
struct Pinch {
    private var scale = 1.0
    private var delivered = 0

    mutating func update(_ delta: Double, column: Int, row: Int) -> Data {
        guard delta.isFinite else { return Data() }
        scale = min(32, max(1 / 32.0, scale + delta))
        let steps = Int((log(scale) / log(1.02)).rounded())
        let change = steps - delivered
        delivered = steps
        let code = change > 0 ? 88 : 89  // SGR Ctrl+Alt wheel up/down
        let report = "\u{1b}[<\(code);\(column);\(row)M"
        return Data(String(repeating: report, count: abs(change)).utf8)
    }
}

func quoted(_ argument: String) -> String {
    "'" + argument.replacingOccurrences(of: "'", with: "'\\''") + "'"
}

let args = CommandLine.arguments
if args.count == 2 && args[1] == "--self-test" {
    var p = Pinch()
    precondition(p.update(0.005, column: 7, row: 3).isEmpty)
    precondition(p.update(0.015, column: 7, row: 3) == Data("\u{1b}[<88;7;3M".utf8))
    precondition(p.update(-0.02, column: 7, row: 3) == Data("\u{1b}[<89;7;3M".utf8))
    precondition(quoted("a'b") == "'a'\\''b'")
    print("Pinch translation passed")
    exit(0)
}

guard args.count >= 3, !args[1].hasPrefix("-") else {
    fail("usage: shw-touch HOST IMAGE [IMAGE ...]")
}
var original = termios()
var size = winsize()
guard tcgetattr(STDIN_FILENO, &original) == 0,
      ioctl(STDIN_FILENO, TIOCGWINSZ, &size) == 0, isatty(STDOUT_FILENO) == 1
else { fail("run in an interactive Mac terminal") }

// Give SSH a tty for size negotiation and resize propagation. Only its
// input passes through the launcher. Graphics go straight to the terminal.
var master: Int32 = -1
var slave: Int32 = -1
guard openpty(&master, &slave, nil, nil, &size) == 0 else { fail("cannot open a pseudo-terminal") }
let ssh = Process()
ssh.executableURL = URL(fileURLWithPath: "/usr/bin/ssh")
let paths = args.dropFirst(2).map(quoted).joined(separator: " ")
ssh.arguments = ["-tt", "-e", "none", "--", args[1], "exec env SHW_TOUCH=1 \"$HOME/.local/bin/shw\" -- " + paths]
ssh.standardInput = FileHandle(fileDescriptor: slave)
let app = NSApplication.shared
app.setActivationPolicy(.prohibited)
let terminal = NSWorkspace.shared.frontmostApplication?.processIdentifier
let input = DispatchSource.makeReadSource(fileDescriptor: STDIN_FILENO, queue: .main)
func send(_ bytes: Data) {
    bytes.withUnsafeBytes { buf in
        var sent = 0
        while sent < buf.count {
            let n = write(master, buf.baseAddress!.advanced(by: sent), buf.count - sent)
            if n < 0 && errno == EINTR { continue }
            if n <= 0 { break }
            sent += n
        }
    }
}
input.setEventHandler {
    let data = FileHandle.standardInput.availableData
    if data.isEmpty { ssh.terminate(); input.cancel() }
    else { send(data) }
}
signal(SIGWINCH, SIG_IGN)
let resize = DispatchSource.makeSignalSource(signal: SIGWINCH, queue: .main)
resize.setEventHandler {
    if ioctl(STDIN_FILENO, TIOCGWINSZ, &size) == 0 {
        _ = ioctl(master, TIOCSWINSZ, &size)
        if ssh.isRunning { kill(ssh.processIdentifier, SIGWINCH) }
    }
}

// Observe only magnification while the launching terminal is frontmost.
// Ordinary two-finger scrolling continues through the terminal's mouse mode.
var pinch = Pinch()
guard let monitor = NSEvent.addGlobalMonitorForEvents(matching: .magnify, handler: { event in
    guard let terminal, NSWorkspace.shared.frontmostApplication?.processIdentifier == terminal,
          ssh.isRunning else { return }
    if event.phase.contains(.began) { pinch = Pinch() }
    send(pinch.update(Double(event.magnification),
                      column: max(1, Int(size.ws_col) / 2),
                      row: max(1, (Int(size.ws_row) - 2) / 2)))
    if event.phase.contains(.ended) || event.phase.contains(.cancelled) { pinch = Pinch() }
}) else { fail("macOS did not enable pinch events") }

ssh.terminationHandler = { process in
    DispatchQueue.main.async {
        NSEvent.removeMonitor(monitor)
        _ = tcsetattr(STDIN_FILENO, TCSANOW, &original)
        exit(process.terminationStatus)
    }
}
do { try ssh.run() } catch { fail(error.localizedDescription) }
close(slave)
var raw = original
cfmakeraw(&raw)
guard tcsetattr(STDIN_FILENO, TCSANOW, &raw) == 0 else {
    ssh.terminate()
    fail("could not enable terminal input")
}
resize.resume()
input.resume()
app.run()
