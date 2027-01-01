/* webOS Now Playing: Homebrew Channel app around the webos-now-playing reporter.
 *
 * - Launched by Home Assistant with params.webhook_url (webostv.command -> system.launcher/launch):
 *   shows the address and saves it only after the user confirms on the remote.
 * - Launched normally: shows whether the reporter runs, where it sends, and what it sent last.
 * Root actions go through Homebrew Channel's exec service. Plain ES5: the TV runs Chromium 53.
 */
(function () {
  'use strict';

  var CONF_DIR = '/home/root/webos-now-playing';     /* outside the app folder: survives app updates */
  var CONF = CONF_DIR + '/config.json';
  var HOOK = '/var/lib/webosbrew/init.d/60-webos-now-playing';
  var LOG = '/tmp/webos-now-playing.log';
  var OLD_HOOK = '/var/lib/webosbrew/init.d/60-tv-now-playing';
  var OLD_CONF_DIR = '/home/root/tv-now-playing';
  /* Strict on purpose: the address ends up in a root shell command. */
  var URL_RE = /^https?:\/\/[A-Za-z0-9.-]+(:[0-9]{1,5})?\/api\/webhook\/[A-Za-z0-9_-]{1,128}$/;
  var appDir = decodeURIComponent(location.pathname.replace(/\/[^\/]*$/, ''));
  var bridges = [];

  function $(id) { return document.getElementById(id); }

  /* ---------- services ---------- */

  function luna(uri, params, cb) {
    var b = new PalmServiceBridge();
    bridges.push(b); /* keep a reference until the reply arrives */
    b.onservicecallback = function (msg) {
      bridges.splice(bridges.indexOf(b), 1);
      var r;
      try { r = JSON.parse(msg); } catch (e) { r = { returnValue: false, errorText: String(e) }; }
      if (cb) { cb(r); }
    };
    b.call(uri, JSON.stringify(params || {}));
  }

  function sh(cmd, cb) {
    luna('luna://org.webosbrew.hbchannel.service/exec', { command: cmd }, cb);
  }

  function q(s) { return "'" + s + "'"; } /* callers only pass validated strings without quotes */

  function launchParams() {
    var raw = (window.webOSSystem && window.webOSSystem.launchParams) ||
              (window.PalmSystem && window.PalmSystem.launchParams) || '{}';
    try { return typeof raw === 'string' ? JSON.parse(raw || '{}') : (raw || {}); } catch (e) { return {}; }
  }

  /* ---------- screens and remote focus ---------- */

  var buttons = [], focus = 0, onBack = null;

  function show(id, btnIds, back, initialFocus) {
    var s = document.querySelectorAll('.screen');
    for (var i = 0; i < s.length; i++) { s[i].className = 'screen' + (s[i].id === id ? ' on' : ''); }
    var all = document.querySelectorAll('.btn');
    for (var j = 0; j < all.length; j++) { all[j].className = 'btn'; } /* clear focus left on other screens */
    buttons = btnIds.map($);
    focus = initialFocus || 0;
    onBack = back;
    paint();
  }

  function paint() {
    for (var i = 0; i < buttons.length; i++) { buttons[i].className = 'btn' + (i === focus ? ' focus' : ''); }
  }

  document.addEventListener('keydown', function (e) {
    var k = e.keyCode;
    if (k === 37) { focus = Math.max(0, focus - 1); paint(); }
    else if (k === 39) { focus = Math.min(buttons.length - 1, focus + 1); paint(); }
    else if (k === 13) { if (buttons[focus]) { buttons[focus].onclick(); } }
    else if (k === 461 || k === 27) { if (onBack) { onBack(); } }  /* remote Back, Esc */
    else { return; }
    e.preventDefault();
  });

  function wireButton(id, fn) {
    var el = $(id);
    el.onclick = fn;
    el.onmouseover = function () { /* magic remote pointer */
      var i = buttons.indexOf(el);
      if (i >= 0) { focus = i; paint(); }
    };
  }

  function closeApp() { window.close(); }

  /* ---------- connect (after confirmation) ---------- */

  function askToConnect(url) {
    $('confirm-url').textContent = url;
    /* Focus starts on Cancel: anything on the network can launch this app with an address. */
    show('confirm', ['btn-ok', 'btn-cancel'], function () { refresh('Not connected: cancelled.', 'bad'); }, 1);
    wireButton('btn-ok', function () { connect(url); });
    wireButton('btn-cancel', function () { refresh('Not connected: cancelled.', 'bad'); });
  }

  function connect(url) {
    if (!URL_RE.test(url) || !/^[A-Za-z0-9._\/-]+$/.test(appDir)) {
      refresh('Not connected: the address or app folder looks wrong.', 'err');
      return;
    }
    show('status', [], null);
    $('st-msg').textContent = 'Connecting…';
    $('st-msg').className = 'hint';
    var conf = '{\\n  "webhook_url": "%s",\\n  "interval": 2,\\n  "heartbeat": 30,\\n  "debug": false\\n}\\n';
    var cmd = [
      'set -e',
      'mkdir -p ' + CONF_DIR,
      'printf ' + q(conf) + ' ' + q(url) + ' > ' + CONF + '.new',
      'chmod 600 ' + CONF + '.new',
      'mv ' + CONF + '.new ' + CONF,
      'chmod 755 ' + q(appDir + '/nowplaying') + ' ' + q(appDir + '/autostart.sh'),
      'ln -sf ' + q(appDir + '/autostart.sh') + ' ' + HOOK,
      /* leftovers of the app under its old ID (dev.homebrew.tvnowplaying, before v0.3.0) */
      'rm -f ' + OLD_HOOK,
      'rm -rf ' + OLD_CONF_DIR,
      'killall nowplaying 2>/dev/null || true',
      'sleep 1',
      q(appDir + '/autostart.sh'),
      'sleep 2',
      'pidof nowplaying >/dev/null && echo started || echo not-started' /* busybox ps shows no args */
    ].join('\n');
    sh(cmd, function (r) {
      if (r.returnValue && /started/.test(r.stdoutString || '') && !/not-started/.test(r.stdoutString)) {
        refresh('Connected. This TV now reports what\'s playing to Home Assistant.', 'ok');
      } else {
        refresh('Connecting failed: ' + (r.stderrString || r.errorText || r.stdoutString || 'unknown error'), 'err');
      }
    });
  }

  /* ---------- status ---------- */

  function maskUrl(u) {
    var m = /^(https?:\/\/[^\/]+)\/api\/webhook\/(.+)$/.exec(u || '');
    if (!m) { return u || 'not connected'; }
    return m[1] + '/api/webhook/' + m[2].slice(0, 6) + '…';
  }

  function ago(secs) {
    var d = Math.max(0, Math.round(Date.now() / 1000 - secs));
    if (d < 90) { return d + ' s ago'; }
    if (d < 5400) { return Math.round(d / 60) + ' min ago'; }
    return Math.round(d / 3600) + ' h ago';
  }

  function setText(id, text, cls) {
    $(id).textContent = text;
    $(id).className = 'v' + (cls ? ' ' + cls : '');
  }

  function refresh(msg, cls) {
    show('status', ['btn-close'], closeApp);
    wireButton('btn-close', closeApp);
    if (msg) {
      $('st-msg').textContent = msg;
      $('st-msg').className = 'hint ' + (cls || '');
    }
    var cmd = [
      'echo "##CONF"; cat ' + CONF + ' 2>/dev/null || true',
      'echo "##RUN"; ps | grep -q "[n]owplaying" && echo yes || echo no',
      'echo "##BOOT"; readlink ' + HOOK + ' 2>/dev/null || { [ -e ' + HOOK + ' ] && echo file || echo none; }',
      'echo "##LAST"; grep " sent: " ' + LOG + ' 2>/dev/null | tail -n 1 || true',
      'echo "##DIAG"; grep " diag: " ' + LOG + ' 2>/dev/null | tail -n 4 || true'
    ].join('\n');
    sh(cmd, function (r) {
      if (!r.returnValue) {
        setText('st-ha', 'Checks unavailable: ' + (r.errorText || 'Homebrew Channel service not reachable'), 'err');
        return;
      }
      var sec = {}, cur = null;
      (r.stdoutString || '').split('\n').forEach(function (line) {
        var m = /^##(\w+)$/.exec(line);
        if (m) { cur = m[1]; sec[cur] = ''; } else if (cur) { sec[cur] += line + '\n'; }
      });
      var url = null;
      try { url = JSON.parse(sec.CONF || '{}').webhook_url; } catch (e) { /* not connected */ }
      setText('st-ha', url ? maskUrl(url) : 'not connected', url ? '' : 'bad');
      var running = /yes/.test(sec.RUN || '');
      setText('st-run', running ? 'running' : 'stopped', running ? 'ok' : 'bad');
      var boot = (sec.BOOT || '').trim();
      setText('st-boot', boot.indexOf(appDir) === 0 ? 'on' : boot === 'file' ? 'on (older manual install)' : 'off',
              boot === 'none' ? 'bad' : 'ok');
      var last = /^(\d+) sent: (.*)$/.exec((sec.LAST || '').trim());
      if (last) {
        var what = '';
        try {
          var s = JSON.parse(last[2]);
          what = (s.title || s.app || 'nothing') + (s.state ? ' (' + s.state + ')' : '');
        } catch (e) { what = 'update'; }
        setText('st-last', what + ', ' + ago(+last[1]));
      } else {
        setText('st-last', 'nothing yet');
      }
      setText('st-diag', (sec.DIAG || '').trim().replace(/^\d+ diag: /gm, '') || 'nothing yet');
    });
  }

  /* ---------- launch / relaunch ---------- */

  function handleLaunch() {
    var p = launchParams();
    if (typeof p.webhook_url === 'string' && p.webhook_url) {
      if (URL_RE.test(p.webhook_url)) {
        askToConnect(p.webhook_url);
      } else {
        refresh('Ignored an address that doesn\'t look like a Home Assistant webhook.', 'err');
      }
    } else {
      refresh();
    }
  }

  document.addEventListener('webOSRelaunch', function () {
    handleLaunch();
    var sys = window.webOSSystem || window.PalmSystem;
    if (sys && sys.activate) { sys.activate(); } /* handlesRelaunch: bring ourselves to the front */
  });

  handleLaunch();
}());
