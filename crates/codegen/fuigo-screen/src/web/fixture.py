#!/usr/bin/env python3
import json, os, socket, subprocess, sys, time
from pathlib import Path
env = os.environ
root = Path.cwd()
events = Path(sys.argv[0]).parent
mode = Path(env['AGENT_BROWSER_EXECUTABLE_PATH']).name
name = env['AGENT_BROWSER_SESSION']
profile = Path(env['AGENT_BROWSER_PROFILE'])
assert profile.resolve() == root / 'profile' and root == Path(env['AGENT_BROWSER_SOCKET_DIR']).resolve()
assert Path(env['AGENT_BROWSER_DOWNLOAD_PATH']).resolve() == root / 'downloads'
assert env['AGENT_BROWSER_FLOW_AUTO'] == '0' and env['AGENT_BROWSER_NO_WEBMCP'] == '1'
assert int(env['AGENT_BROWSER_IDLE_TIMEOUT_MS']) > 0
assert json.loads(Path(env['AGENT_BROWSER_CONFIG']).read_text()) == {}
assert not any('AGENT_BROWSER_' + k in env for k in ['RESTORE','ARGS','CDP','CAPTURE'])
def mark(event, value=''):
    path = events / (mode + event)
    pending = path.with_suffix(event + '.pending')
    pending.write_text(str(value))
    pending.replace(path)
if 'AGENT_BROWSER_DAEMON' in env:
    mark('.root', root)
    mark('.daemon', os.getpid())
    if mode == 'starting':
        time.sleep(20)
    server = socket.socket(socket.AF_UNIX)
    server.bind(name + '.sock')
    server.listen()
    control, _ = server.accept()
    commands = control.makefile()
    def answer_info():
        pid = os.getppid() if mode == 'foreign' else os.getpid()
        info = {'data': {'session': name, 'backgroundPid': pid}}
        control.sendall((json.dumps(info) + '\n').encode())
    assert json.loads(commands.readline())['action'] == 'session_info'
    answer_info()
    if mode == 'foreign':
        if commands.readline():
            mark('.unexpected')
        mark('.disconnected')
        sys.exit(0)
    if mode == 'launching':
        while not (events / (mode + '.called')).exists():
            time.sleep(.01)
    browser = 'import sys; sys.stdin.read()'
    if mode == 'leftover':
        browser += '; import time; time.sleep(2)'
    if mode == 'launching':
        browser = 'import time; time.sleep(20)'
    child = subprocess.Popen([sys.executable, '-c', browser], stdin=subprocess.PIPE, preexec_fn=os.setpgrp)
    mark('.browser', child.pid)
    if mode == 'idle_exit':
        while not (events / (mode + '.exit')).exists():
            time.sleep(.01)
        child.stdin.close()
        sys.exit(child.wait())
    while (action := json.loads(commands.readline())['action']) == 'session_info':
        answer_info()
    assert action == 'close'
    mark('.close')
    if mode == 'launching':
        child.wait()
    if mode == 'stuck':
        child.stdin.close()
        child.wait()
        time.sleep(20)
    child.stdin.close()
    if mode != 'leftover':
        status = child.wait()
        if mode != 'launching':
            assert status == 0
    sys.exit(0)
assert sys.argv[1:] == ['mcp', '--tools', 'core', '--no-webmcp']
mark('.server', os.getpid())
draft = None
for line in sys.stdin:
    msg = json.loads(line)
    if msg['method'] == 'notifications/initialized':
        continue
    if msg['method'] == 'initialize':
        result = {'serverInfo': {'version':'0.45.1'}}
    elif msg['method'] == 'tools/list':
        schema = {'properties': {key:{} for key in
            'selector text url session extraArgs path screenshotDir all capture future format timeoutMs tab key'.split()}}
        result = {'tools': [{'name':'agent_browser_' + tool, 'description':'Driver words',
            'inputSchema':dict(schema, required=['selector'] if tool == 'fill' else [])}
            for tool in 'open fill wait_for_selector screenshot get_url close eval new_tool tab_new tab_switch read press'.split()]}
    else:
        assert msg['method'] == 'tools/call'
        args = msg['params']['arguments']
        assert 'consequence' not in args
        mark('.called')
        if mode == 'launching':
            cli = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(20)'])
            mark('.cli', cli.pid)
            cli.wait()
            sys.exit(0)
        if mode == 'hanging':
            while not (events / (mode + '.close')).exists():
                time.sleep(.01)
            sys.exit(0)
        result = {'content':[{'type':'text','text':'untouched'}],
                  'arguments':args, 'profile':str(profile), 'session':name}
        if mode == 'stuck' and 'timeoutMs' in args:
            result = {'isError':True, 'structuredContent':{'exitCode':None}}
        if mode in ('draft', 'pending_fill', 'pending_url'):
            if mode == 'pending_' + msg['params']['name'].split('_')[-1]:
                mark('.waiting')
                while not (events / (mode + '.resume')).exists():
                    time.sleep(.01)
            if msg['params']['name'] == 'agent_browser_fill':
                draft = args['text']
            elif msg['params']['name'] == 'agent_browser_press':
                mark('.pressed')
                draft = None
            result['draft'] = draft
    sys.stdout.write(json.dumps({'jsonrpc':'2.0','id':msg['id'],'result':result}) + '\n')
    sys.stdout.flush()
