// macOS Ghostty launcher for hcom, run as `osascript -l JavaScript -e <this file> ...`.
//   open auto|split|tab|window SCRIPT CWD    prints SURFACE_UUID
//   close SURFACE_UUID
// Apple events reach one Ghostty even with several running, and Application()
// can't address another by PID, so every call below talks to this one.
const ghostty = Application('com.mitchellh.ghostty');
const MODES = ['auto', 'split', 'tab', 'window'];

// macos-applescript=false and a denied Automation prompt both report -1743.
const NOT_PERMITTED = -1743;
// A Ghostty too old to have a scripting dictionary.
const NOT_UNDERSTOOD = -1708;
const OBJECT_GONE = -1728;
const TIMED_OUT = -1712;

const AUTOMATION_FIX = 'set macos-applescript = true and allow Ghostty under ' +
    'System Settings > Privacy & Security > Automation';

const START_POLLS = 50;
const START_POLL_SECONDS = 0.1;

function errorCode(error) {
    return Number(error.errorNumber);
}

function windowCount() {
    try {
        return ghostty.windows().length;
    } catch (error) {
        // A starting app can't answer yet, but a refusal won't change.
        if (errorCode(error) === NOT_PERMITTED) throw error;
        return 0;
    }
}

// Waits for Ghostty's own first window so the agent can open a tab in it rather
// than racing it. That window keeps its shell, which stays open beside the agent.
// With initial-window=false the wait runs out and the launch opens its own.
function startGhostty() {
    ghostty.launch();
    for (let i = 0; i < START_POLLS && windowCount() === 0; i++) delay(START_POLL_SECONDS);
}

function shellQuote(value) {
    return "'" + value.replace(/'/g, "'\\''") + "'";
}

// A launch has no stdin, so use process metadata rather than `tty`. Every
// ancestor counts: agents run inside hcom's PTY, so only an outer TTY is Ghostty's.
function callerTTYs() {
    const task = $.NSTask.alloc.init;
    const output = $.NSPipe.pipe;
    task.launchPath = '/bin/ps';
    task.arguments = ['-axo', 'pid=,ppid=,tty='];
    task.standardOutput = output;
    task.launch;
    const data = output.fileHandleForReading.readDataToEndOfFile;
    task.waitUntilExit;
    if (task.terminationStatus !== 0) throw new Error('Cannot determine launcher TTY');
    const text = ObjC.unwrap($.NSString.alloc.initWithDataEncoding(data, $.NSUTF8StringEncoding));
    const processes = {};
    text.split('\n').forEach(function (line) {
        const fields = line.trim().split(/\s+/);
        if (fields.length === 3) processes[fields[0]] = {parent: fields[1], tty: fields[2]};
    });
    let pid = String($.NSProcessInfo.processInfo.processIdentifier);
    const visited = {};
    const ttys = [];
    while (processes[pid] && !visited[pid]) {
        visited[pid] = true;
        const process = processes[pid];
        if (process.tty !== '??' && process.tty !== '?') {
            const tty = '/dev/' + process.tty;
            if (ttys.indexOf(tty) === -1) ttys.push(tty);
        }
        pid = process.parent;
    }
    return ttys;
}

function launcherTab(ttys) {
    if (!ttys.length) return null;
    const windows = ghostty.windows();
    for (let w = 0; w < windows.length; w++) {
        const tabs = windows[w].tabs();
        for (let t = 0; t < tabs.length; t++) {
            const panes = tabs[t].terminals();
            for (let p = 0; p < panes.length; p++) {
                if (ttys.indexOf(panes[p].tty()) !== -1) return {window: windows[w], tab: tabs[t]};
            }
        }
    }
    return null;
}

// Runs once the pane exists, so its failure must not reach the fallback in run().
function paneId(readId) {
    try {
        return readId();
    } catch (error) {
        throw new Error('Ghostty opened a pane but did not report its ID: ' + error.message);
    }
}

// Breadth-first splitting of tree-ordered leaves produces a grid:
// 1 -> right; 2 -> down; 3 -> down in the other column; 4 -> right.
// Existing manual layouts are approximated because scripting has no sizes.
function splitTab(tab, config) {
    const panes = tab.terminals();
    const level = Math.floor(Math.log(panes.length) / Math.LN2);
    const pane = ghostty.split(panes[2 * (panes.length - Math.pow(2, level))], {
        direction: level % 2 === 0 ? 'right' : 'down',
        withConfiguration: config
    });
    return paneId(function () { return pane.id(); });
}

function openPane(mode, script, cwd) {
    if (!ghostty.running()) startGhostty();
    let anchor;
    try {
        anchor = launcherTab(callerTTYs());
    } catch (error) {
        if (errorCode(error) !== TIMED_OUT) throw error;
        // An unanswered Automation prompt ends here, before any pane exists.
        return openUnmanaged(script, 'the Automation prompt went unanswered', AUTOMATION_FIX);
    }
    const config = {
        command: '/bin/bash ' + shellQuote(script),
        initialWorkingDirectory: cwd
    };
    if (mode === 'window' || !(anchor || ghostty.windows.length)) {
        const window = ghostty.newWindow({withConfiguration: config});
        return paneId(function () { return window.terminals()[0].id(); });
    }
    // Without a launcher tab, auto leaves the tab the user is looking at alone.
    if (mode === 'tab' || (mode === 'auto' && !anchor)) {
        const tab = ghostty.newTab({
            in: anchor ? anchor.window : ghostty.frontWindow,
            withConfiguration: config
        });
        return paneId(function () { return tab.terminals()[0].id(); });
    }
    return splitTab(anchor ? anchor.tab : ghostty.frontWindow.selectedTab, config);
}

function openUnmanaged(script, reason, fix) {
    const task = $.NSTask.alloc.init;
    task.launchPath = '/usr/bin/open';
    task.arguments = ['-na', 'Ghostty.app', '--args', '-e', 'bash', script];
    task.launch;
    task.waitUntilExit;
    if (task.terminationStatus !== 0) throw new Error('Cannot open Ghostty: ' + reason);
    // hcom shows stderr lines with this prefix even when the launch succeeds.
    console.log('hcom: Opened a separate Ghostty window that hcom kill cannot close: ' +
        reason.replace(/\.$/, '') + '. To manage panes, ' + fix + '.');
    return '';
}

function closePane(id) {
    if (!/^[0-9A-Fa-f-]{36}$/.test(id)) throw new Error('Invalid Ghostty pane ID');
    if (!ghostty.running()) return ''; // The app and therefore its pane are already gone.
    const pane = ghostty.terminals.byId(id);
    if (!pane.exists()) return '';
    try {
        ghostty.close(pane);
    } catch (error) {
        // The pane can disappear between the existence check and close.
        if (errorCode(error) !== OBJECT_GONE) throw error;
    }
    return '';
}

function run(args) {
    if (args[0] === 'close' && args.length === 2) return closePane(args[1]);
    if (args[0] !== 'open' || args.length !== 4 || MODES.indexOf(args[1]) === -1) {
        throw new Error('Usage: open auto|split|tab|window SCRIPT CWD | close PANE_UUID');
    }
    try {
        return openPane(args[1], args[2], args[3]);
    } catch (error) {
        const code = errorCode(error);
        if (code !== NOT_PERMITTED && code !== NOT_UNDERSTOOD) throw error;
        return openUnmanaged(args[2], error.message,
            code === NOT_UNDERSTOOD ? 'update Ghostty' : AUTOMATION_FIX);
    }
}
