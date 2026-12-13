// The failure-only repair card. Rust pushes views through window.__dshDoctor;
// everything the card asks for goes back as a dsh-window:// verb.
(function () {
  var zh = (window.__DSH_LANG__ || 'zh') === 'zh';
  function t(chinese, english) {
    return zh ? chinese : english;
  }
  function id(name) {
    return document.getElementById(name);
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

  var card = id('doctor');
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
  // Whether the conversation has the window to itself. The error page only
  // ever shows the card's opening: a sentence, the warnings and one button.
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
  // does stays the page's: see index.html.
  var pageActions = document.querySelector('#error .actions');

  id('doctor-title').textContent = t('AI 修复', 'AI repair');
  // Still finding its feet: say so beside the title.
  var beta = el('span', 'doctor-beta', 'Beta');
  beta.title = t('测试中的功能，结果仅供参考', 'An early feature: check what it suggests');
  id('doctor-title').appendChild(beta);
  id('doctor-intro').textContent = t(
    '用你在 dsh 里配置的 AI 查明原因；确认后，它可以直接帮你修好。',
    'The AI you configured in dsh finds the cause and, once you agree, fixes it.'
  );
  begin.textContent = t('开始诊断', 'Diagnose');
  id('doctor-privacy').textContent = t(
    '只发送脱敏后的报错、插件列表和配置片段，不含 API Key。修改前会先备份，可一键撤销。',
    'Only the redacted error, plugin list and config excerpts are sent, never API keys. Changes are backed up first and can be undone.'
  );
  input.placeholder = t('继续追问，或补充你看到的情况…', 'Ask a follow-up, or add what you saw…');
  send.textContent = t('发送', 'Send');
  id('doctor-undo').textContent = t('撤销 AI 的修改', 'Undo the AI\'s changes');
  id('doctor-logs').textContent = t('日志', 'Logs');
  id('doctor-config').textContent = t('配置', 'Config');
  id('doctor-back').title = t('返回报错页', 'Back to the error');
  id('doctor-back').setAttribute('aria-label', id('doctor-back').title);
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

    // On the error page: one sentence, the warnings, one button. On the
    // diagnosis screen: the conversation and a box to carry it on.
    id('doctor-intro').hidden = open || !!messages.length;
    id('doctor-failure').hidden = !open;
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
    if (models.length || view.defaultModel) return defaultLabel(view);
    return t('选择模型', 'Pick a model');
  }

  // `value` null is the key entry rather than a model.
  function menuItem(text, value, selected) {
    var item = el('button', 'doctor-menu-item' + (selected ? ' selected' : ''));
    item.type = 'button';
    item.setAttribute('role', 'option');
    item.setAttribute('aria-selected', selected ? 'true' : 'false');
    item.appendChild(el('span', '', text));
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
    var at = items.indexOf(document.activeElement);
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
            t(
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

  function repair(action) {
    if (action.restarts) {
      document.body.classList.remove('failed', 'retryable', 'rescuable', 'fixable');
      id('status').textContent = t('正在启动 dsh…', 'Starting dsh…');
    }
    var verb = 'doctor-act?id=' + encodeURIComponent(action.id);
    if (action.plugin) verb += '&plugin=' + encodeURIComponent(action.plugin);
    signal(verb);
  }

  function roleLabel(role) {
    if (role === 'user') return t('你', 'You');
    if (role === 'error') return t('Doctor（出错）', 'Doctor (error)');
    if (role === 'note') return t('提示', 'Note');
    return 'Doctor';
  }

  // The diagnosis screen is a class on the page: the error page's own parts
  // step aside and the card takes the window. Only while the page shows a
  // failure (see doctor.css), so a restart's progress still shows.
  function setOpen(value) {
    if (open === value) return;
    open = value;
    document.body.classList.toggle('doctor-open', open);
    if (open) {
      var foot = card.querySelector('.doctor-foot');
      foot.insertBefore(pageActions, foot.firstChild);
    } else {
      id('error').insertBefore(pageActions, id('error-ask'));
    }
    drawn = 0;
    closeMenu();
    var scroller = id('doctor-body');
    scroller.scrollTop = 0;
    document.body.scrollTop = 0;
    if (open) {
      setTimeout(function () {
        scroller.scrollTop = scroller.scrollHeight;
      }, 0);
    }
  }

  window.__dshDoctor = render;

  // Appended by the page's own "copy details" button, so there is one report
  // with everything in it rather than two buttons with half each.
  window.__dshDoctorReport = function () {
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
  };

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
  document.addEventListener('keydown', function (event) {
    if (event.key !== 'Escape' || event.defaultPrevented || !open || !menu.hidden) return;
    if (event.target === keyInput) return;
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
    if (!pickerBox.contains(event.target)) closeMenu();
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
  id('doctor-undo').addEventListener('click', function () {
    signal('doctor-undo');
  });
  id('doctor-logs').addEventListener('click', function () {
    signal('doctor-logs');
  });
  id('doctor-config').addEventListener('click', function () {
    signal('doctor-config');
  });
})();
