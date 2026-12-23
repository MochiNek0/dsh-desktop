// The repair card. Rust pushes views through window.__dshDoctor; everything
// the card asks for goes back as a dsh-window:// verb.
//
// One file, two places. On the loading page it fills the `#doctor` section
// index.html leaves for it: a startup failure. Injected into dsh's own page by
// the app (see src-tauri/src/doctor.rs, `overlay_script`), it draws nothing
// until Rust sends a view of a failure dsh reported while serving; it then
// builds the same card inside a shadow root over dsh's page, first as a small
// notice in the corner and, once the user asks, as the whole conversation.
(function () {
  if (window.top !== window.self) return;

  function t(chinese, english) {
    return (window.__DSH_LANG__ || 'zh') === 'zh' ? chinese : english;
  }
  function signal(verb) {
    window.location.href = 'dsh-window://' + verb;
  }
  function el(tag, className, text) {
    var node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined) node.textContent = text;
    return node;
  }

  // Line icons, drawn in the text colour. The shapes are Lucide's (ISC).
  function icon(paths, size) {
    return '<svg class="doctor-icon" viewBox="0 0 24 24" width="' + (size || 16) + '" height="' + (size || 16) +
      '" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">' +
      paths.map(function (d) { return '<path d="' + d + '"/>'; }).join('') + '</svg>';
  }
  var ICON = {
    sparkles: icon([
      'M9.937 15.5A2 2 0 0 0 8.5 14.063l-6.135-1.582a.5.5 0 0 1 0-.962L8.5 9.936A2 2 0 0 0 9.937 8.5l1.582-6.135a.5.5 0 0 1 .963 0L14.063 8.5A2 2 0 0 0 15.5 9.937l6.135 1.581a.5.5 0 0 1 0 .964L15.5 14.063a2 2 0 0 0-1.437 1.437l-1.582 6.135a.5.5 0 0 1-.963 0z',
      'M20 3v4', 'M22 5h-4'
    ], 16),
    back: icon(['m15 18-6-6 6-6'], 16),
    down: icon(['m6 9 6 6 6-6'], 14),
    close: icon(['M18 6 6 18', 'm6 6 12 12'], 16),
    send: icon(['m5 12 7-7 7 7', 'M12 19V5'], 16),
    check: icon(['M20 6 9 17l-5-5'], 14)
  };

  // The card's parts, written once for both places.
  var MARKUP =
    '<header class="doctor-head">' +
    '<button id="doctor-back" class="doctor-back doctor-iconbtn" type="button">' + ICON.back + '</button>' +
    '<span class="doctor-spark">' + ICON.sparkles + '</span>' +
    '<h3 id="doctor-title"></h3>' +
    '<div class="doctor-picker" id="doctor-picker" hidden>' +
    '<button id="doctor-model" type="button" aria-haspopup="listbox" aria-expanded="false">' +
    '<span id="doctor-model-label"></span>' + ICON.down +
    '</button>' +
    '<div id="doctor-menu" role="listbox" hidden></div>' +
    '</div>' +
    '<button id="doctor-close" class="doctor-close doctor-iconbtn" type="button" hidden>' + ICON.close + '</button>' +
    '</header>' +
    '<div id="doctor-body">' +
    '<p id="doctor-intro"></p>' +
    '<details id="doctor-failure">' +
    '<summary><span id="doctor-failure-title"></span><span id="doctor-failure-toggle"></span></summary>' +
    '<pre id="doctor-failure-detail"></pre>' +
    '</details>' +
    '<ul id="doctor-warnings" hidden></ul>' +
    '<div id="doctor-chat" role="log" aria-live="polite" hidden></div>' +
    '</div>' +
    '<div id="doctor-progress" role="status" hidden>' +
    '<span class="doctor-spinner" aria-hidden="true"></span>' +
    '<span id="doctor-doing"></span>' +
    '<span id="doctor-elapsed"></span>' +
    '<button id="doctor-stop" class="link" type="button"></button>' +
    '</div>' +
    '<form id="doctor-key" hidden>' +
    '<p id="doctor-key-title"></p>' +
    '<div class="doctor-key-row">' +
    '<input id="doctor-key-input" type="password" autocomplete="off" spellcheck="false" maxlength="300">' +
    '<button id="doctor-key-use" class="primary" type="submit"></button>' +
    '<button id="doctor-key-cancel" class="link" type="button"></button>' +
    '</div>' +
    '<p id="doctor-key-note"></p>' +
    '</form>' +
    '<button id="doctor-start" class="primary" type="button"></button>' +
    '<p id="doctor-privacy"></p>' +
    '<form id="doctor-form" hidden>' +
    '<textarea id="doctor-input" rows="1" maxlength="4000"></textarea>' +
    '<button id="doctor-send" type="submit"></button>' +
    '</form>' +
    '<footer class="doctor-foot">' +
    '<span id="doctor-meta"></span>' +
    '<span class="doctor-links">' +
    '<button id="doctor-undo" class="link danger" type="button" hidden></button>' +
    '<button id="doctor-logs" class="link" type="button"></button>' +
    '<button id="doctor-config" class="link" type="button"></button>' +
    '</span>' +
    '</footer>';

  // The card itself. `root` is where its parts are looked up (the document,
  // or the shadow root over dsh's page); `runtime` says which of the two.
  function mount(root, card, runtime, host) {
    function id(name) {
      return root.getElementById(name);
    }
    // Where an event really came from: inside a shadow root, a listener on
    // the document only sees the host.
    function origin(event) {
      return event.composedPath ? event.composedPath()[0] : event.target;
    }
    function inside(event, node) {
      var path = event.composedPath ? event.composedPath() : [event.target];
      for (var i = 0; i < path.length; i++) if (path[i] === node) return true;
      return false;
    }

    var chat = id('doctor-chat');
    var input = id('doctor-input');
    var send = id('doctor-send');
    var form = id('doctor-form');
    var picker = id('doctor-model');
    var pickerBox = id('doctor-picker');
    var menu = id('doctor-menu');
    var keyForm = id('doctor-key');
    var keyInput = id('doctor-key-input');
    var begin = id('doctor-start');
    var progress = id('doctor-progress');

    var lastDoctor = null;
    var busySince = 0;
    var ticker = null;
    // Which answers' step lists are open, by position, so a redraw while the
    // next run streams in does not fold them away.
    var openSteps = {};
    // How many messages the last render drew, so a new one is scrolled to.
    var drawn = 0;
    // The key form, opened from the picker rather than asked for by Rust.
    var keyWanted = false;
    // Whether the conversation has the window to itself. Off it, the card is
    // only its opening: a sentence, the warnings and one button -- under the
    // error on the loading page, as a notice in the corner over dsh's.
    // Wherever there is a conversation the diagnosis screen is where it shows,
    // without a button to press for it -- including after a restart, when the
    // page may have been loaded afresh. Only the back button leaves it, and
    // only for the failure it was pressed on.
    var open = false;
    // The failure the back button was pressed on, if it was.
    var leftOn = null;
    // The error page's own buttons (restart, start without plugins, the host
    // fix, copy details). The diagnosis screen takes the very same elements
    // into its footer rather than copies of them, so what each one shows and
    // does stays the page's: see index.html. dsh's page has none.
    var pageActions = runtime ? null : document.querySelector('#error .actions');

    id('doctor-title').textContent = t('AI 修复', 'AI repair');
    // Still finding its feet: say so beside the title.
    var beta = el('span', 'doctor-beta', 'Beta');
    beta.title = t('测试中的功能，结果仅供参考', 'An early feature: check what it suggests');
    id('doctor-title').appendChild(beta);
    id('doctor-intro').textContent = runtime
      ? t(
          'dsh 刚才出错了，AI 可以找出原因并帮你修复。',
          'Something in dsh just failed. AI can find the cause and fix it for you.'
        )
      : t(
          'AI 会用你在 dsh 里配置的模型找出原因，经你确认后直接修复。',
          'AI finds the cause with the model you set up in dsh and, with your OK, fixes it.'
        );
    begin.textContent = t('开始诊断', 'Diagnose');
    id('doctor-privacy').textContent = t(
      '仅发送脱敏后的报错与配置片段，不含 API Key。修改前自动备份，可一键撤销。',
      'Only redacted errors and config excerpts are sent, never API keys. Changes are backed up and can be undone.'
    );
    input.placeholder = t('继续追问，或补充你看到的情况…', 'Ask a follow-up, or add what you saw…');
    send.innerHTML = ICON.send;
    send.title = t('发送', 'Send');
    send.setAttribute('aria-label', send.title);
    id('doctor-undo').textContent = t('撤销 AI 的修改', 'Undo the AI\'s changes');
    id('doctor-logs').textContent = t('日志', 'Logs');
    id('doctor-config').textContent = t('配置', 'Config');
    id('doctor-back').title = runtime ? t('收起', 'Minimise') : t('返回报错页', 'Back to the error');
    id('doctor-back').setAttribute('aria-label', id('doctor-back').title);
    id('doctor-close').title = t('关闭', 'Close');
    id('doctor-close').setAttribute('aria-label', id('doctor-close').title);
    id('doctor-close').hidden = !runtime;
    id('doctor-failure-toggle').textContent = t('查看报错', 'Show the error');
    picker.title = t('诊断用的模型', 'Model used for the diagnosis');
    id('doctor-key-title').textContent = t(
      '填入 DeepSeek API Key，用 DeepSeek 来诊断和修复',
      'Enter a DeepSeek API key to diagnose and repair with DeepSeek'
    );
    keyInput.placeholder = 'sk-…';
    id('doctor-key-use').textContent = t('使用', 'Use');
    id('doctor-key-cancel').textContent = t('取消', 'Cancel');
    id('doctor-key-note').textContent = t(
      '只保存在内存里，用于这次修复，退出应用即丢弃，不会写入 dsh 的配置。',
      'Kept in memory for this repair only, gone when the app quits, and never written into dsh\'s settings.'
    );

    function ask(text) {
      signal('doctor-ask?text=' + encodeURIComponent(text));
    }

    function canAsk(view) {
      return !!(view && view.active && !view.busy && !view.blocked);
    }

    // Whether anything has been asked about the failure on screen. A card
    // carried over from a repair that did not work starts again after its note.
    function askedSinceFailure(messages) {
      for (var i = messages.length - 1; i >= 0; i--) {
        if (messages[i].role === 'note') return false;
        if (messages[i].role === 'user') return true;
      }
      return false;
    }

    function render(view) {
      lastDoctor = view;
      card.hidden = !view.active;
      if (!view.active) {
        stopTicker();
        setOpen(false);
        return;
      }
      var messages = view.messages || [];
      var asked = askedSinceFailure(messages);
      var ready = canAsk(view);
      var failure = view.failure ? view.failure.title + '\n' + view.failure.detail : '';
      if (leftOn !== null && leftOn !== failure) leftOn = null;
      setOpen(!!messages.length && leftOn === null);

      // Off the diagnosis screen: one sentence, the warnings, one button. On
      // it: the conversation and a box to carry it on. The notice over dsh's
      // page also says what failed, since there is no error page above it.
      id('doctor-intro').hidden = open || !!messages.length;
      id('doctor-failure').hidden = !open && !runtime;
      if (view.failure) {
        id('doctor-failure-title').textContent = view.failure.title || '';
        id('doctor-failure-detail').textContent = view.failure.detail || '';
      }
      if (!open) {
        begin.hidden = false;
        begin.disabled = messages.length ? false : !ready;
        begin.textContent = messages.length
          ? t('继续诊断', 'Back to the diagnosis')
          : view.checking
            ? t('正在检查环境…', 'Checking the environment…')
            : runtime
              ? t('让 AI 诊断', 'Diagnose with AI')
              : t('开始诊断', 'Diagnose');
      } else {
        begin.hidden = asked || !!view.busy;
        begin.disabled = !ready;
        begin.textContent = view.checking
          ? t('正在检查环境…', 'Checking the environment…')
          : t('重新诊断', 'Diagnose again');
      }
      id('doctor-privacy').hidden = !!messages.length;
      form.hidden = !open || !asked || !!view.busy;
      send.disabled = !ready;
      input.disabled = !ready;
      // Closing the notice drops the failure; not while something runs on it.
      id('doctor-close').disabled = !!view.busy;

      renderPicker(view);
      renderKey(view);
      renderWarnings(view);
      renderChat(view, messages);
      renderProgress(view);
      renderFoot(view);
    }

    // Asked for by Rust when no model could be found, or opened from the picker.
    function renderKey(view) {
      var show = (!!view.needsKey || keyWanted) && !view.busy && !view.blocked;
      var opening = show && keyForm.hidden;
      keyForm.hidden = !show;
      id('doctor-key-cancel').hidden = !!view.needsKey && !keyWanted;
      if (opening) {
        keyInput.value = '';
        setTimeout(function () {
          keyForm.scrollIntoView({ block: 'nearest' });
          keyInput.focus();
        }, 0);
      }
    }

    // dsh's default first, then every configured model by provider, then the
    // DeepSeek key. A button and a menu drawn like the rest of the app; the
    // menu is only rebuilt when what it lists changes, so it stays open across
    // the redraws a running request brings.
    function renderPicker(view) {
      var models = view.models || [];
      pickerBox.hidden = !!view.blocked || !!view.checking;
      picker.disabled = !!view.busy;
      if (picker.disabled) closeMenu();
      id('doctor-model-label').textContent = pickedLabel(view, models);
      var key = JSON.stringify([models, view.defaultModel, view.choice || '', !!view.hasKey]);
      if (menu.dataset.key === key) return;
      menu.dataset.key = key;
      menu.textContent = '';
      if (models.length || view.defaultModel) {
        menu.appendChild(menuItem(defaultLabel(view), '', !view.choice));
      }
      var group = null;
      models.forEach(function (model) {
        if (model.group !== group) {
          group = model.group;
          menu.appendChild(el('div', 'doctor-menu-group', group));
        }
        menu.appendChild(menuItem(model.name, model.id, view.choice === model.id));
      });
      if (menu.childNodes.length) menu.appendChild(el('div', 'doctor-menu-rule'));
      if (view.hasKey) {
        menu.appendChild(menuItem(t('DeepSeek（你填入的 API Key）', 'DeepSeek (your API key)'), view.keyChoice, view.choice === view.keyChoice));
      }
      var change = menuItem(view.hasKey ? t('更换 DeepSeek API Key…', 'Change the DeepSeek API key…') : t('填入 DeepSeek API Key…', 'Enter a DeepSeek API key…'), null, false);
      change.classList.add('action');
      menu.appendChild(change);
    }

    function defaultLabel(view) {
      return t('dsh 默认', 'dsh default') + (view.defaultModel ? t('（', ' (') + short(view.defaultModel) + t('）', ')') : '');
    }

    function pickedLabel(view, models) {
      if (view.choice && view.choice === view.keyChoice) return t('DeepSeek · API Key', 'DeepSeek · API key');
      for (var i = 0; i < models.length; i++) {
        if (models[i].id === view.choice) return models[i].name;
      }
      // The button only needs the model; the menu says it is dsh's default.
      if (view.defaultModel) return short(view.defaultModel);
      if (models.length) return t('dsh 默认', 'dsh default');
      return t('选择模型', 'Pick a model');
    }

    // `value` null is the key entry rather than a model.
    function menuItem(text, value, selected) {
      var item = el('button', 'doctor-menu-item' + (selected ? ' selected' : ''));
      item.type = 'button';
      item.setAttribute('role', 'option');
      item.setAttribute('aria-selected', selected ? 'true' : 'false');
      item.appendChild(el('span', '', text));
      if (selected) item.insertAdjacentHTML('beforeend', ICON.check);
      item.addEventListener('click', function () {
        closeMenu();
        if (value === null) {
          keyWanted = true;
          if (lastDoctor) render(lastDoctor);
          return;
        }
        signal('doctor-model?id=' + encodeURIComponent(value));
      });
      return item;
    }

    function openMenu() {
      if (picker.disabled || !menu.childNodes.length) return;
      menu.hidden = false;
      picker.setAttribute('aria-expanded', 'true');
      // Opens upward when the window has more room above the button than below.
      menu.classList.remove('up');
      var box = picker.getBoundingClientRect();
      var below = window.innerHeight - box.bottom;
      if (below < Math.min(menu.scrollHeight, 300) + 12 && box.top > below) menu.classList.add('up');
      var current = menu.querySelector('.selected') || menu.querySelector('.doctor-menu-item');
      if (current) current.focus();
    }

    function closeMenu() {
      if (menu.hidden) return;
      menu.hidden = true;
      picker.setAttribute('aria-expanded', 'false');
    }

    function moveFocus(step) {
      var items = Array.prototype.slice.call(menu.querySelectorAll('.doctor-menu-item'));
      var at = items.indexOf(root.activeElement);
      var next = items[(at + step + items.length) % items.length];
      if (next) next.focus();
    }

    function short(modelId) {
      var slash = String(modelId).indexOf('/');
      return slash < 0 ? modelId : modelId.slice(slash + 1);
    }

    // Only what needs attention; a healthy environment says nothing.
    function renderWarnings(view) {
      var list = id('doctor-warnings');
      list.textContent = '';
      var rows = [];
      if (view.blocked) rows.push({ status: 'error', text: view.blocked });
      (view.checks || []).forEach(function (item) {
        if (item.status === 'warn' || item.status === 'error') {
          if (view.blocked && item.detail === view.blocked) return;
          rows.push({ status: item.status, text: item.name + t('：', ': ') + item.detail });
        }
      });
      rows.forEach(function (row) {
        list.appendChild(el('li', row.status, row.text));
      });
      list.hidden = !rows.length;
    }

    function renderChat(view, messages) {
      chat.textContent = '';
      messages.forEach(function (message, index) {
        var role = message.role;
        if (role === 'user') {
          chat.appendChild(el('div', 'doctor-msg user', message.content));
          return;
        }
        if (role === 'note') {
          chat.appendChild(el('div', 'doctor-msg note', message.content));
          return;
        }
        var row = el('div', 'doctor-msg ' + (role === 'error' ? 'error' : 'assistant'));
        if (message.steps && message.steps.length) row.appendChild(stepList(message.steps, index));
        var body = el('div');
        if (role === 'assistant') rich(body, message.content);
        else body.textContent = message.content;
        row.appendChild(body);
        if (message.changes && message.changes.length) {
          var changed = el('div', 'doctor-changes');
          changed.appendChild(el('strong', '', t('已修改', 'Changed')));
          var list = el('ul');
          message.changes.forEach(function (change) {
            list.appendChild(el('li', '', change));
          });
          changed.appendChild(list);
          row.appendChild(changed);
        }
        // The repairs the model proposed, as buttons. Rust only sends them for
        // the latest answer and checks each again when it is pressed. After a
        // repair that changed something there is one: the restart that checks
        // it, which is the user's to press.
        var actions = message.actions || [];
        var verifying = !!(message.changes && message.changes.length);
        if (actions.length && verifying) {
          row.appendChild(
            el(
              'p',
              'doctor-verify',
              runtime
                ? t(
                    '改动已经写入，重启 dsh 后才会生效。重启后再做一次刚才失败的操作，看问题是否解决；不想要这些改动，可以点底部的「撤销 AI 的修改」。',
                    'The changes are saved and take effect when dsh restarts. After the restart, do again what failed to see whether it is fixed, or press "Undo the AI\'s changes" at the bottom if you do not want them.'
                  )
                : t(
                    '改动已经写入，重启 dsh 后才会生效。确认没问题就点下面的按钮；不想要这些改动，可以点底部的「撤销 AI 的修改」。',
                    'The changes are saved and take effect when dsh restarts. Press the button below when you are ready, or "Undo the AI\'s changes" at the bottom if you do not want them.'
                  )
            )
          );
        }
        if (actions.length) {
          var bar = el('div', 'doctor-repairs');
          actions.forEach(function (action, position) {
            var label = verifying && action.id === 'restart'
              ? t('重启 dsh 验证修复', 'Restart dsh to check the fix')
              : action.label;
            var button = el('button', position === 0 ? 'primary' : '', label);
            button.type = 'button';
            button.disabled = !canAsk(view);
            button.addEventListener('click', function () {
              repair(action);
            });
            bar.appendChild(button);
          });
          row.appendChild(bar);
        }
        chat.appendChild(row);
      });
      chat.hidden = !open || !messages.length;
      // The page scrolls rather than the conversation: bring a new message's
      // top into view, so a long answer is read from its start.
      if (open && messages.length > drawn && chat.lastChild) {
        var newest = chat.lastChild;
        setTimeout(function () {
          newest.scrollIntoView({ block: 'nearest' });
        }, 0);
      }
      drawn = messages.length;
    }

    // What the agent looked at, folded: the answer is what matters, the trail
    // is there for whoever wants to check it.
    function stepList(steps, index) {
      var box = el('details', 'doctor-steps');
      box.open = !!openSteps[index];
      box.addEventListener('toggle', function () {
        openSteps[index] = box.open;
      });
      box.appendChild(el('summary', '', t('查看了 ' + steps.length + ' 处', steps.length + (steps.length === 1 ? ' step' : ' steps'))));
      var list = el('ol');
      steps.forEach(function (step) {
        list.appendChild(el('li', '', step));
      });
      box.appendChild(list);
      return box;
    }

    // While a run is going: the pixel wave from the loading page, what it is
    // doing right now, how long it has taken, and a way to stop it.
    function renderProgress(view) {
      var active = !!view.busy;
      progress.hidden = !active;
      if (!active) {
        busySince = 0;
        stopTicker();
        return;
      }
      if (!busySince) busySince = Date.now();
      var steps = view.steps || [];
      var doing = steps.length
        ? steps[steps.length - 1]
        : view.repairing
          ? t('正在准备修复', 'Getting ready to repair')
          : t('正在连接 AI', 'Connecting to the AI');
      id('doctor-doing').textContent = doing;
      // An undo, or a repair left running across a restart, cannot be stopped.
      id('doctor-stop').hidden = !view.busy || view.cancellable === false;
      id('doctor-stop').disabled = false;
      id('doctor-stop').textContent = t('取消', 'Cancel');
      tick();
      startTicker();
    }

    function tick() {
      var seconds = Math.max(0, Math.floor((Date.now() - busySince) / 1000));
      id('doctor-elapsed').textContent = t(seconds + ' 秒', seconds + 's');
    }

    function startTicker() {
      if (!ticker) ticker = setInterval(tick, 1000);
    }

    function stopTicker() {
      if (ticker) clearInterval(ticker);
      ticker = null;
    }

    function renderFoot(view) {
      var meta = id('doctor-meta');
      meta.textContent = view.model ? view.model + route(view.network) : '';
      var undo = id('doctor-undo');
      undo.hidden = !view.canUndo;
    }

    function repair(action) {
      if (action.restarts && !runtime) {
        document.body.classList.remove('failed', 'retryable', 'rescuable', 'fixable');
        id('status').textContent = t('正在启动 dsh…', 'Starting dsh…');
      }
      var verb = 'doctor-act?id=' + encodeURIComponent(action.id);
      if (action.plugin) verb += '&plugin=' + encodeURIComponent(action.plugin);
      signal(verb);
    }

    // The diagnosis screen. On the loading page it is a class on the page:
    // the error page's own parts step aside and the card takes the window,
    // only while the page shows a failure (see doctor.css), so a restart's
    // progress still shows. Over dsh's page it is a class on the overlay,
    // which turns the corner notice into a dialog (see doctor-overlay.css).
    function setOpen(value) {
      if (open === value) return;
      open = value;
      if (runtime) {
        host.classList.toggle('open', open);
      } else {
        document.body.classList.toggle('doctor-open', open);
        if (open) {
          var foot = card.querySelector('.doctor-foot');
          foot.insertBefore(pageActions, foot.firstChild);
        } else {
          id('error').insertBefore(pageActions, id('error-ask'));
        }
        document.body.scrollTop = 0;
      }
      drawn = 0;
      closeMenu();
      var scroller = id('doctor-body');
      scroller.scrollTop = 0;
      if (open) {
        setTimeout(function () {
          scroller.scrollTop = scroller.scrollHeight;
        }, 0);
      }
    }

    // Appended by the page's own "copy details" button, so there is one report
    // with everything in it rather than two buttons with half each.
    function report() {
      var view = lastDoctor;
      if (!view || !view.active) return '';
      var lines = [t('—— 环境检查 ——', '--- Environment ---')];
      (view.checks || []).forEach(function (item) {
        lines.push(item.name + ': ' + item.detail);
      });
      var messages = view.messages || [];
      if (messages.length) {
        lines.push('', t('—— AI 修复 ——', '--- AI repair ---'));
        if (view.model) lines.push(t('模型：', 'Model: ') + view.model + route(view.network));
        messages.forEach(function (message) {
          lines.push('', roleLabel(message.role) + t('：', ':'), message.content);
          (message.changes || []).forEach(function (change) {
            lines.push('  * ' + change);
          });
        });
      }
      return lines.join('\n');
    }

    begin.addEventListener('click', function () {
      if (!lastDoctor) return;
      var fresh = !(lastDoctor.messages || []).length;
      if (!open && !fresh) {
        // Back to the conversation the back button left.
        leftOn = null;
        render(lastDoctor);
        return;
      }
      // A new one: the question's own message opens the screen.
      if (canAsk(lastDoctor)) ask('');
    });
    function leave() {
      var failure = lastDoctor && lastDoctor.failure;
      leftOn = failure ? failure.title + '\n' + failure.detail : '';
      setOpen(false);
      if (lastDoctor) render(lastDoctor);
    }
    id('doctor-back').addEventListener('click', leave);
    id('doctor-close').addEventListener('click', function () {
      signal('doctor-dismiss');
    });
    document.addEventListener('keydown', function (event) {
      if (event.key !== 'Escape' || event.defaultPrevented || !open || !menu.hidden) return;
      if (origin(event) === keyInput) return;
      leave();
    });
    picker.addEventListener('click', function () {
      if (menu.hidden) openMenu();
      else closeMenu();
    });
    menu.addEventListener('keydown', function (event) {
      if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
        event.preventDefault();
        moveFocus(event.key === 'ArrowDown' ? 1 : -1);
      } else if (event.key === 'Escape' || event.key === 'Tab') {
        // Escape here closes the menu only, not the diagnosis screen too.
        if (event.key === 'Escape') event.preventDefault();
        closeMenu();
        picker.focus();
      }
    });
    picker.addEventListener('keydown', function (event) {
      if (event.key === 'ArrowDown') {
        event.preventDefault();
        openMenu();
      }
    });
    document.addEventListener('mousedown', function (event) {
      if (!inside(event, pickerBox)) closeMenu();
    });
    window.addEventListener('blur', closeMenu);
    keyForm.addEventListener('submit', function (event) {
      event.preventDefault();
      var key = keyInput.value.trim();
      if (!key) return;
      keyInput.value = '';
      keyWanted = false;
      signal('doctor-key?key=' + encodeURIComponent(key));
    });
    id('doctor-key-cancel').addEventListener('click', function () {
      keyWanted = false;
      keyInput.value = '';
      if (lastDoctor) render(lastDoctor);
    });
    id('doctor-stop').addEventListener('click', function () {
      id('doctor-stop').disabled = true;
      signal('doctor-cancel');
    });
    form.addEventListener('submit', function (event) {
      event.preventDefault();
      if (send.disabled) return;
      var text = input.value.trim();
      if (!text) return;
      input.value = '';
      ask(text);
    });
    // Enter sends and Shift+Enter breaks the line — except while an input
    // method is composing, where Enter picks the candidate (Chinese, Japanese).
    input.addEventListener('keydown', function (event) {
      if (event.key !== 'Enter' || event.shiftKey || event.isComposing || event.keyCode === 229) {
        return;
      }
      event.preventDefault();
      form.requestSubmit();
    });
    // dsh's page lets keystrokes bubble to its own shortcuts; typing into the
    // card is not one.
    if (runtime) {
      card.addEventListener('keydown', function (event) {
        if (event.key !== 'Escape') event.stopPropagation();
      });
    }
    id('doctor-undo').addEventListener('click', function () {
      signal('doctor-undo');
    });
    id('doctor-logs').addEventListener('click', function () {
      signal('doctor-logs');
    });
    id('doctor-config').addEventListener('click', function () {
      signal('doctor-config');
    });

    return { render: render, report: report };
  }

  // A small, safe subset of Markdown, since models write it whatever they are
  // told: code blocks, headings and list markers, **bold** and `code`. Built
  // from text nodes — nothing the model says is ever parsed as HTML.
  function rich(box, text) {
    box.className = 'doctor-rich';
    var parts = String(text).split(/```[^\n]*\n?/);
    var blank = false;
    parts.forEach(function (part, index) {
      if (index % 2 === 1) {
        box.appendChild(el('pre', '', part.replace(/\n$/, '')));
        blank = false;
        return;
      }
      part.split('\n').forEach(function (line) {
        if (!line.trim()) {
          if (!blank && box.lastChild) box.appendChild(el('div', 'gap'));
          blank = true;
          return;
        }
        blank = false;
        var row = el('div');
        var heading = /^\s*#{1,6}\s+(.*)$/.exec(line);
        var bullet = /^\s*[-*•]\s+(.*)$/.exec(line);
        var numbered = /^\s*(\d+)[.)、]\s+(.*)$/.exec(line);
        if (heading) {
          var strong = el('strong');
          inline(strong, heading[1]);
          row.appendChild(strong);
        } else if (bullet || numbered) {
          // The marker and the text are the row's only two boxes: the text's
          // pieces, words and `code` alike, flow inside one span, rather than
          // each becoming a column of its own in the flex row.
          row.className = 'item';
          row.appendChild(el('span', 'bullet', bullet ? '•' : numbered[1] + '.'));
          var text = el('span', 'text');
          inline(text, bullet ? bullet[1] : numbered[2]);
          row.appendChild(text);
        } else {
          inline(row, line);
        }
        box.appendChild(row);
      });
    });
  }

  function inline(parent, text) {
    text.split(/(\*\*[^*]+\*\*|`[^`]+`)/).forEach(function (piece) {
      if (!piece) return;
      if (/^\*\*[^*]+\*\*$/.test(piece)) parent.appendChild(el('strong', '', piece.slice(2, -2)));
      else if (/^`[^`]+`$/.test(piece)) parent.appendChild(el('code', '', piece.slice(1, -1)));
      else parent.appendChild(document.createTextNode(piece));
    });
  }

  // How the last request got out. A proxy that failed while a direct
  // connection worked is itself a finding about this machine.
  function route(network) {
    if (!network) return '';
    if (network.proxyFailed) {
      return t(' · 代理不通，已直连', ' · proxy failed, went direct');
    }
    if (network.route === 'proxy') return t(' · 经代理', ' · via proxy');
    return '';
  }

  function roleLabel(role) {
    if (role === 'user') return t('你', 'You');
    if (role === 'error') return t('Doctor（出错）', 'Doctor (error)');
    if (role === 'note') return t('提示', 'Note');
    return 'Doctor';
  }

  // ------------------------------------------------- the loading page --

  var section = document.getElementById('doctor');
  if (section) {
    if (!section.firstElementChild) section.innerHTML = MARKUP;
    var page = mount(document, section, false, null);
    window.__dshDoctor = page.render;
    window.__dshDoctorReport = page.report;
    return;
  }

  // ------------------------------------------------------ dsh's page --

  // Run as an initialization script, before anything is parsed: nothing is
  // built until a runtime failure arrives, since most pages never see one. The
  // loading page runs this too, and its own copy of this file, loaded at the
  // end of its body, replaces the hook with the branch above.
  var overlay = null;
  window.__dshDoctor = function (view) {
    if (!overlay) {
      if (!view || !view.active || !view.runtime || !document.body) return;
      overlay = build();
    }
    overlay.render(view);
  };

  function build() {
    var holder = document.createElement('div');
    holder.setAttribute('data-dsh-doctor', '');
    // Under the app's own cards and dialogs, over everything of dsh's. The
    // holder takes no clicks; what is drawn in it does.
    holder.style.cssText =
      'position:fixed;inset:0;z-index:2147483643;pointer-events:none;display:block;' +
      'margin:0;padding:0;border:0;background:none;';
    var shadow = holder.attachShadow({ mode: 'open' });
    var style = document.createElement('style');
    style.textContent = (window.__DSH_DOCTOR_CSS__ || '').replace(/:root\b/g, ':host');
    shadow.appendChild(style);
    var wrap = document.createElement('div');
    wrap.className = 'rt';
    var card = document.createElement('section');
    card.id = 'doctor';
    card.hidden = true;
    card.innerHTML = MARKUP;
    wrap.appendChild(card);
    shadow.appendChild(wrap);
    document.body.appendChild(holder);
    // dsh's theme is the page's; the card follows it. See `theme_watcher`.
    if (window.__dshDoctorPaint) window.__dshDoctorPaint(wrap);
    // A click on the dimmed page outside the dialog puts it back in the corner.
    wrap.addEventListener('mousedown', function (event) {
      if (event.target === wrap && wrap.classList.contains('open')) {
        var back = shadow.getElementById('doctor-back');
        if (back) back.click();
      }
    });
    return mount(shadow, card, true, wrap);
  }
})();
