/* ============================================================================
   OWB plate components — window.OWBPlate
   Plain DOM factories for the instrument-plate UI. No framework, no build
   step; load plate.css alongside this file. Every factory takes a descriptor
   object and returns a handle whose `.el` is the root node to append.

   Public surface
   -------------
   knob({ id, label, min, max, step, value, defaultValue, size, format, unit,
          disabled, dashed, lcd, onEdit, onInput, onCommit, onContextMenu })
     size: 52 | 46 | 40 | 34 (default 52). format(value) -> string.
     lcd: an lcd() handle — double-click types into it. onEdit({initial,
     commit}) overrides that. Vertical drag (Shift = 10x finer), wheel-free;
     double-click edits, right-click resets to defaultValue (or calls
     onContextMenu({event, handle, reset}) when the descriptor supplies one),
     Arrow keys step (Shift = 10x finer), Home/End to min/max, PageUp/PageDown
     = 10 steps.
     Handle: { el, knobEl, valueEl, arc, getValue(), setValue(v, {raw}),
               setPending(text), setSubMark(text), setDisabled(b), setDashed(b),
               setLabel(text), focus() }

   switch({ id, label, options, value, size, scale, disabled, onChange })
     options: ['Linear', ...] or [{label, value}, ...]. Click cycles, vertical or
     horizontal drag steps one option per DETENT pixels (up/right = next), mouse
     wheel steps, click the printed scale or the value window to pick, Arrow keys
     step, Home/End. onChange(value, i).
     Handle: { el, knobEl, winEl, getValue(), getIndex(), setValue(v) [silent],
               setIndex(i) [silent], setDisabled(b), focus() }

   rocker({ id, label, options, value, disabled, onChange })
     Handle: { el, getValue(), getIndex(), setValue(v) [silent],
               setIndex(i) [silent], setDisabled(b), focus() }

   keycap({ label, sub, on, disabled, onClick, className })
     Click calls onClick(handle, event); without onClick a boolean `on`
     toggles on click. Handle: { el, setOn(b), getOn(), toggle(),
     setDisabled(b), setLabel(text), focus() }

   lcd({ text, key, value, right, onCommit, onCancel, editable })
     `text` is split at the first space into key + value (explicit key/value
     win). Click -> edit the value, Enter commits, Esc cancels, blur cancels.
     typeValue({ initial, onCommit, onCancel }) starts an entry session (used
     by knob double-click; the commit value is the raw typed string, and
     onCommit may return false to reject it).
     Handle: { el, setText(text), setKey(text), setValue(text), setRight(text),
               getText(), typeValue(opts), isEditing() }

   panel({ id, index, title, chip, children, className })
     chip: 'SIGNAL' | 'SCREEN' | 'AUDIO' | {label, kind:'sig'|'scr'}.
     children: node | array of nodes. Handle: { el, add(node), setTitle(t),
     setChip(chip), setError(b) }

   strip({ rows, recessed })
     rows: [{label, value}] or [label, value] or [cell, cell, ...].
     Handle: { el, setValue(rowIndex, text) }

   screenInset({ index, title, chip, caption, children })
     Slate panel variant; caption defaults to PREVIEW ONLY · NEVER IN THE
     AUDIO. Handle: panel handle + setCaption(text).

   crt({ size, src, alt, chinLeft, chinRight, chin, children })
     size: 512 (default) or 264 (compact bezel). children go inside the glass.
     Handle: { el, bezel, glass, chin, setChin(left, right) }

   statusStrip({ led, message, legend, file, tempo, muted, boldLead })
     led: true | 'pwr' | 'live'. legend: false | true | {signal, screen}.
     Handle: { el, setMessage(t), setFile(t), setTempo(t), setLed(b) }

   Rules: no layout reads anywhere here, no innerHTML rebuilds of a live
   control, text/attributes written only when their value changes, no global
   document listeners.
   ========================================================================== */
(function () {
  'use strict';

  var SVG_NS = 'http://www.w3.org/2000/svg';
  var ARC_R = 19.5;
  var ARC_CX = 28;
  var ARC_CY = 28;

  function el(tag, cls, text) {
    var node = document.createElement(tag);
    if (cls) node.className = cls;
    if (text !== undefined && text !== null) node.textContent = String(text);
    return node;
  }

  function svgEl(tag, attrs) {
    var node = document.createElementNS(SVG_NS, tag);
    if (attrs) {
      for (var k in attrs) {
        if (Object.prototype.hasOwnProperty.call(attrs, k) && attrs[k] !== undefined) {
          node.setAttribute(k, String(attrs[k]));
        }
      }
    }
    return node;
  }

  function num(v, fallback) {
    return (typeof v === 'number' && isFinite(v)) ? v : fallback;
  }

  function clamp(v, lo, hi) {
    return v < lo ? lo : (v > hi ? hi : v);
  }

  function toggleClass(node, cls, on) {
    if (on) node.classList.add(cls);
    else node.classList.remove(cls);
  }

  function stepDecimals(step) {
    if (!(step > 0)) return 0;
    var s = String(step);
    var e = s.indexOf('e-');
    if (e >= 0) {
      var mant = s.slice(0, e);
      var dot = mant.indexOf('.');
      return Math.min(10, (dot >= 0 ? mant.length - dot - 1 : 0) + parseInt(s.slice(e + 2), 10));
    }
    var i = s.indexOf('.');
    return i < 0 ? 0 : Math.min(10, s.length - i - 1);
  }

  function snapTo(v, base, unit) {
    if (!(unit > 0)) return Number(v.toFixed(6));
    var k = Math.round((v - base) / unit);
    var out = base + k * unit;
    return Number(out.toFixed(Math.min(10, stepDecimals(unit) + 2)));
  }

  function parseNumber(text) {
    if (typeof text === 'number') return isFinite(text) ? text : null;
    var s = String(text == null ? '' : text).trim();
    if (!s) return null;
    s = s.replace(/\u2212/g, '-').replace(/\u00a0/g, ' ');
    // End-anchored: trailing junk is a refusal, not a prefix to truncate. A single comma
    // with no dot is a decimal point (French keyboards).
    if (s.indexOf(',') >= 0 && s.indexOf('.') < 0 && (s.match(/,/g) || []).length === 1) {
      s = s.replace(',', '.');
    }
    var m = s.match(/^[+-]?(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?$/);
    if (!m) return null;
    var v = parseFloat(m[0]);
    return isFinite(v) ? v : null;
  }

  function appendChildren(parent, children) {
    if (children === undefined || children === null || children === false) return;
    if (Array.isArray(children)) {
      for (var i = 0; i < children.length; i++) appendChildren(parent, children[i]);
      return;
    }
    if (typeof children === 'string' || typeof children === 'number') {
      parent.appendChild(document.createTextNode(String(children)));
      return;
    }
    if (children.nodeType) parent.appendChild(children);
  }

  function appendContent(node, content) {
    if (content === undefined || content === null) return;
    if (content.nodeType) { node.appendChild(content); return; }
    if (Array.isArray(content)) {
      for (var i = 0; i < content.length; i++) appendContent(node, content[i]);
      return;
    }
    node.appendChild(document.createTextNode(String(content)));
  }

  function normalizeOptions(options) {
    var out = [];
    var list = Array.isArray(options) ? options : [];
    for (var i = 0; i < list.length; i++) {
      var o = list[i];
      if (o && typeof o === 'object') {
        out.push({ label: o.label !== undefined ? String(o.label) : String(o.value), value: o.value !== undefined ? o.value : o.label });
      } else {
        out.push({ label: String(o), value: o });
      }
    }
    return out;
  }

  function resolveIndex(opts, value) {
    if (value === undefined || value === null) return 0;
    for (var i = 0; i < opts.length; i++) {
      if (opts[i].value === value) return i;
    }
    if (typeof value === 'number' && value >= 0 && value < opts.length && Math.floor(value) === value) {
      return value;
    }
    return 0;
  }

  /* ------------------------------ knob scale ------------------------------ */
  function makeScale() {
    var svg = svgEl('svg', { 'class': 'pl-ks', viewBox: '0 0 56 56', 'aria-hidden': 'true', focusable: 'false' });
    var g = svgEl('g', { fill: 'none', 'stroke-linecap': 'butt', 'class': 'pl-scale' });
    g.appendChild(svgEl('path', {
      'class': 'pl-scale-outer',
      d: 'M10.18 45.82A25.2 25.2 0 1 1 45.82 45.82',
      stroke: 'currentColor', 'stroke-width': '1.5', opacity: '.95'
    }));
    g.appendChild(svgEl('path', {
      'class': 'pl-scale-inner',
      d: 'M13.01 42.99A21.2 21.2 0 1 1 42.99 42.99',
      stroke: 'currentColor', 'stroke-width': '.8', opacity: '.4'
    }));
    g.appendChild(svgEl('path', {
      'class': 'pl-ticks',
      d: 'M9.19 46.81L11.60 44.40 M2.70 36.22L4.79 35.54 M1.73 23.84L3.90 24.18 ' +
         'M6.48 12.36L8.26 13.66 M15.92 4.30L16.92 6.26 M40.08 4.30L39.08 6.26 ' +
         'M49.52 12.36L47.74 13.66 M54.27 23.84L52.10 24.18 M53.30 36.22L51.21 35.54 ' +
         'M46.81 46.81L44.40 44.40',
      stroke: 'currentColor', 'stroke-width': '1.9', opacity: '1'
    }));
    g.appendChild(svgEl('path', {
      'class': 'pl-detent',
      d: 'M28 1.0V4.9',
      stroke: '#5a92e0', 'stroke-width': '2.4', opacity: '1'
    }));
    svg.appendChild(g);
    var arc = svgEl('path', { 'class': 'pl-arc', d: '' });
    svg.appendChild(arc);
    return { svg: svg, arc: arc };
  }

  function polar(deg) {
    var r = deg * Math.PI / 180;
    return [ARC_CX + ARC_R * Math.sin(r), ARC_CY - ARC_R * Math.cos(r)];
  }

  function round2(v) {
    return Math.round(v * 100) / 100;
  }

  function arcPath(t) {
    if (!(t > 0.0005)) return '';
    if (t > 1) t = 1;
    var sweep = t * 270;
    var p0 = polar(-135);
    var p1 = polar(-135 + sweep);
    var large = sweep > 180 ? 1 : 0;
    return 'M' + round2(p0[0]) + ' ' + round2(p0[1]) +
      'A' + ARC_R + ' ' + ARC_R + ' 0 ' + large + ' 1 ' + round2(p1[0]) + ' ' + round2(p1[1]);
  }

  function setKnobAngle(knobEl, t) {
    var deg = -135 + clamp(t, 0, 1) * 270;
    var str = (Math.round(deg * 10) / 10) + 'deg';
    if (knobEl.__plAngle !== str) {
      knobEl.__plAngle = str;
      knobEl.style.setProperty('--pl-a', str);
    }
  }

  function setArc(arc, t) {
    var d = arcPath(t);
    if (arc.__plD !== d) {
      arc.__plD = d;
      arc.setAttribute('d', d);
    }
  }

  /* --------------------------------- knob --------------------------------- */
  function knob(desc) {
    desc = desc || {};
    var min = num(desc.min, 0);
    var max = num(desc.max, 1);
    if (max < min) { var tmp = min; min = max; max = tmp; }
    var step = num(desc.step, 0.01);
    if (step < 0) step = -step;
    var value = clamp(num(desc.value, min), min, max);
    var defaultValue = desc.defaultValue !== undefined
      ? clamp(num(desc.defaultValue, value), min, max)
      : value;
    var size = desc.size === 46 || desc.size === 40 || desc.size === 34 ? desc.size : 52;
    var fmt = typeof desc.format === 'function'
      ? desc.format
      : function (v) { return String(Number(v.toFixed(6))); };
    var unit = desc.unit !== undefined && desc.unit !== null ? String(desc.unit) : '';
    var disabled = !!desc.disabled;
    var dashed = !!desc.dashed;

    // The snap grid is anchored at the descriptor's default instead of `min`: a registry
    // default is an exact grid point, so boot rounding never drifts 0.01 into 0.0101.
    // Values are clamped after snapping — a grid anchored off `max` could round past it.
    function snapBase() {
      return isFinite(defaultValue) ? Number(defaultValue) : 0;
    }

    function snapClamp(v, unit) {
      return clamp(snapTo(v, snapBase(), unit), min, max);
    }

    var wrap = el('div', 'pl-ctl pl-kn');
    if (desc.id) wrap.setAttribute('data-param', String(desc.id));

    var labelEl = null;
    if (desc.label !== undefined && desc.label !== null && desc.label !== '') {
      labelEl = el('span', 'pl-lg', desc.label);
      wrap.appendChild(labelEl);
    }

    var knobEl = el('div', 'pl-knob pl-knob--' + size);
    knobEl.setAttribute('role', 'slider');
    knobEl.setAttribute('tabindex', '0');
    knobEl.setAttribute('aria-orientation', 'vertical');
    knobEl.setAttribute('aria-valuemin', String(min));
    knobEl.setAttribute('aria-valuemax', String(max));
    knobEl.setAttribute('aria-label', String(desc.label || desc.id || 'value'));
    if (desc.id) knobEl.setAttribute('data-param', String(desc.id));

    var scale = makeScale();
    knobEl.appendChild(scale.svg);
    var cap = el('span', 'pl-kc');
    cap.appendChild(el('i'));
    knobEl.appendChild(cap);
    wrap.appendChild(knobEl);

    var valueEl = el('span', 'pl-vl');
    var valueText = el('span', 'pl-vl-t');
    valueEl.appendChild(valueText);
    if (unit) valueEl.appendChild(el('small', null, unit));
    wrap.appendChild(valueEl);

    var lastStr = null;
    var lastNow = null;
    var lastText = null;
    // Pending value-slot text (MIDI learn shows `LEARN …` here) and the optional
    // sub-mark line under the label (`CC n` for a bound knob).
    var pendingText = null;
    var subEl = null;

    function render() {
      var t = max > min ? (value - min) / (max - min) : 0;
      setKnobAngle(knobEl, t);
      setArc(scale.arc, t);
      var str = pendingText !== null ? pendingText : String(fmt(value));
      if (str !== lastStr) {
        lastStr = str;
        valueText.textContent = str;
      }
      if (unit && str !== lastText) {
        lastText = str;
        knobEl.setAttribute('aria-valuetext', str + ' ' + unit);
      } else if (!unit && str !== lastText) {
        lastText = str;
        knobEl.setAttribute('aria-valuetext', str);
      }
      var now = String(value);
      if (now !== lastNow) {
        lastNow = now;
        knobEl.setAttribute('aria-valuenow', now);
      }
    }

    function applyAriaDisabled() {
      if (disabled) {
        knobEl.setAttribute('aria-disabled', 'true');
        knobEl.setAttribute('tabindex', '-1');
        knobEl.classList.add('is-disabled');
      } else {
        knobEl.removeAttribute('aria-disabled');
        knobEl.setAttribute('tabindex', '0');
        knobEl.classList.remove('is-disabled');
      }
    }

    function applyDashed() {
      toggleClass(knobEl, 'is-dashed', dashed);
    }

    function setValueSilent(v, raw) {
      v = clamp(num(v, value), min, max);
      if (!raw && step > 0) v = snapClamp(v, step);
      if (v === value) return false;
      value = v;
      render();
      return true;
    }

    function applyUser(v, opts) {
      v = clamp(num(v, value), min, max);
      if (v === value) return false;
      value = v;
      render();
      if (opts && opts.input && typeof desc.onInput === 'function') desc.onInput(value);
      if (opts && opts.commit && typeof desc.onCommit === 'function') desc.onCommit(value);
      return true;
    }

    function unitFor(shift) {
      if (!(step > 0)) {
        var base = max > min ? (max - min) / 100 : 0.01;
        return shift ? base / 10 : base;
      }
      return shift ? step / 10 : step;
    }

    /* pointer drag — vertical, pointer capture, Shift = 10x finer */
    var drag = null;

    knobEl.addEventListener('pointerdown', function (e) {
      if (disabled) return;
      if (e.pointerType === 'mouse' && e.button !== 0) return;
      e.preventDefault();
      drag = { id: e.pointerId, x: e.clientX, y: e.clientY, acc: value, start: value, moved: false };
      try { knobEl.setPointerCapture(e.pointerId); } catch (err) { /* older engines */ }
      knobEl.classList.add('is-dragging');
      knobEl.focus({ preventScroll: true });
    });

    knobEl.addEventListener('pointermove', function (e) {
      if (!drag || e.pointerId !== drag.id) return;
      // Vertical (up = increase) or horizontal (right = increase) travel both drive
      // the value; the dominant axis wins so a diagonal drag does not double-count.
      var dy = drag.y - e.clientY;
      var dx = e.clientX - drag.x;
      if (dy === 0 && dx === 0) return;
      drag.x = e.clientX;
      drag.y = e.clientY;
      drag.moved = true;
      var span = max > min ? max - min : 0;
      var travel = Math.abs(dy) >= Math.abs(dx) ? dy : dx;
      var dv = (travel / 200) * span * (e.shiftKey ? 0.1 : 1);
      drag.acc = clamp(drag.acc + dv, min, max);
      var next = snapClamp(drag.acc, unitFor(e.shiftKey));
      applyUser(next, { input: true });
    });

    function endDrag(e) {
      if (!drag || (e && e.pointerId !== drag.id)) return;
      try { knobEl.releasePointerCapture(drag.id); } catch (err) { /* already released */ }
      knobEl.classList.remove('is-dragging');
      var changed = drag.moved && value !== drag.start;
      drag = null;
      if (changed && typeof desc.onCommit === 'function') desc.onCommit(value);
    }

    knobEl.addEventListener('pointerup', endDrag);
    knobEl.addEventListener('pointercancel', endDrag);

    knobEl.addEventListener('keydown', function (e) {
      if (disabled) return;
      if (e.key === 'Enter') {
        e.preventDefault();
        e.stopPropagation();
        openEditor();
        return;
      }
      var dir = 0;
      var jump = null;
      switch (e.key) {
        case 'ArrowUp':
        case 'ArrowRight':
          dir = 1; break;
        case 'ArrowDown':
        case 'ArrowLeft':
          dir = -1; break;
        case 'PageUp':
          dir = 10; break;
        case 'PageDown':
          dir = -10; break;
        case 'Home':
          jump = min; break;
        case 'End':
          jump = max; break;
        default:
          return;
      }
      e.preventDefault();
      e.stopPropagation();
      var next;
      if (jump !== null) {
        // Home/End land exactly on the bound, never a snapped step short of it.
        next = clamp(jump, min, max);
      } else {
        var unit = unitFor(e.shiftKey);
        next = snapClamp(value + dir * unit, unit);
      }
      applyUser(next, { input: true, commit: true });
    });

    function resetToDefault() {
      var target = snapClamp(clamp(defaultValue, min, max), unitFor(false));
      applyUser(target, { input: true, commit: true });
    }

    knobEl.addEventListener('contextmenu', function (e) {
      e.preventDefault();
      if (disabled) return;
      if (typeof desc.onContextMenu === 'function') {
        desc.onContextMenu({ event: e, handle: handle, reset: resetToDefault });
        return;
      }
      resetToDefault();
    });

    function commitText(text) {
      var parsed = parseNumber(text);
      if (parsed === null) return false;
      var next = snapClamp(clamp(parsed, min, max), unitFor(false));
      applyUser(next, { input: true, commit: true });
      return true;
    }

    function openEditor() {
      if (disabled) return;
      var initial = String(fmt(value));
      if (typeof desc.onEdit === 'function') {
        desc.onEdit({ initial: initial, commit: commitText, handle: handle });
      } else if (desc.lcd && typeof desc.lcd.typeValue === 'function') {
        desc.lcd.typeValue({ initial: initial, onCommit: commitText });
      }
    }

    knobEl.addEventListener('dblclick', function (e) {
      e.preventDefault();
      openEditor();
    });
    // The value slot click is the documented second way into exact entry.
    valueEl.addEventListener('click', function (e) {
      e.stopPropagation();
      openEditor();
    });

    var handle = {
      el: wrap,
      knobEl: knobEl,
      valueEl: valueEl,
      arc: scale.arc,
      getValue: function () { return value; },
      setValue: function (v, opts) { return setValueSilent(v, Boolean(opts && opts.raw)); },
      // Grow the range for a loaded document value (e.g. a transition longer than the
      // default max): raises the bound so setValue no longer truncates it.
      setMax: function (m) {
        m = num(m, max);
        if (!(m > max)) return handle;
        max = m;
        if (value > max) { value = max; render(); }
        knobEl.setAttribute('aria-valuemax', String(max));
        return handle;
      },
      // Value-slot text override (MIDI learn shows `LEARN …`); null restores the value.
      setPending: function (text) {
        var next = text === null || text === undefined ? null : String(text);
        if (next === pendingText) return handle;
        pendingText = next;
        toggleClass(wrap, 'is-learn', pendingText !== null);
        toggleClass(knobEl, 'is-learn', pendingText !== null);
        render();
        return handle;
      },
      // Sub-mark line under the label (`CC n` for a MIDI-bound knob); empty hides it.
      setSubMark: function (text) {
        var s = text === null || text === undefined ? '' : String(text);
        if (!s) {
          if (subEl) subEl.hidden = true;
          toggleClass(wrap, 'is-cc', false);
          return handle;
        }
        if (!subEl) {
          subEl = el('span', 'pl-sub');
          if (labelEl && labelEl.parentNode === wrap) {
            wrap.insertBefore(subEl, labelEl.nextSibling);
          } else {
            wrap.insertBefore(subEl, knobEl);
          }
        }
        if (subEl.hidden) subEl.hidden = false;
        if (subEl.textContent !== s) subEl.textContent = s;
        toggleClass(wrap, 'is-cc', true);
        return handle;
      },
      setDisabled: function (b) { disabled = !!b; applyAriaDisabled(); return handle; },
      setDashed: function (b) { dashed = !!b; applyDashed(); return handle; },
      setLabel: function (text) {
        if (!labelEl) {
          labelEl = el('span', 'pl-lg');
          wrap.insertBefore(labelEl, knobEl);
        }
        labelEl.textContent = String(text);
        knobEl.setAttribute('aria-label', String(text));
        return handle;
      },
      focus: function () { knobEl.focus(); return handle; }
    };

    applyAriaDisabled();
    applyDashed();
    render();
    return handle;
  }

  /* -------------------------------- switch -------------------------------- */
  function switchControl(desc) {
    desc = desc || {};
    var opts = normalizeOptions(desc.options);
    if (!opts.length) opts = [{ label: '', value: '' }];
    var idx = resolveIndex(opts, desc.value);
    var size = desc.size === 40 || desc.size === 46 || desc.size === 52 ? desc.size : 34;
    var disabled = !!desc.disabled;

    var wrap = el('div', 'pl-ctl pl-sw');
    if (desc.id) wrap.setAttribute('data-param', String(desc.id));

    var labelEl = null;
    if (desc.label !== undefined && desc.label !== null && desc.label !== '') {
      labelEl = el('span', 'pl-lg', desc.label);
      wrap.appendChild(labelEl);
    }

    var knobEl = el('div', 'pl-knob pl-knob--' + size);
    knobEl.setAttribute('role', 'slider');
    knobEl.setAttribute('tabindex', '0');
    knobEl.setAttribute('aria-valuemin', '0');
    knobEl.setAttribute('aria-valuemax', String(opts.length - 1));
    knobEl.setAttribute('aria-label', String(desc.label || desc.id || 'option'));
    var scale = makeScale();
    knobEl.appendChild(scale.svg);
    var cap = el('span', 'pl-kc');
    cap.appendChild(el('i'));
    knobEl.appendChild(cap);
    wrap.appendChild(knobEl);

    var winEl = el('span', 'pl-win');
    wrap.appendChild(winEl);

    var showScale = desc.scale !== false && opts.length > 1 && opts.length <= 6;
    var scaleItems = [];
    var scaleEl = null;
    if (showScale) {
      scaleEl = el('div', 'pl-swscale');
      for (var i = 0; i < opts.length; i++) {
        if (i > 0) scaleEl.appendChild(el('span', 'pl-swsep', '\u00b7'));
        var item = el('i', 'pl-swit', opts[i].label);
        item.setAttribute('data-index', String(i));
        (function (index) {
          item.addEventListener('click', function (e) {
            e.stopPropagation();
            if (disabled) return;
            select(index, true);
          });
        })(i);
        scaleItems.push(item);
        scaleEl.appendChild(item);
      }
      wrap.appendChild(scaleEl);
    }

    var lastWin = null;

    function render() {
      var t = opts.length > 1 ? idx / (opts.length - 1) : 0;
      setKnobAngle(knobEl, t);
      setArc(scale.arc, t);
      var label = opts[idx].label;
      var shown = String(label).toUpperCase();
      if (shown !== lastWin) {
        lastWin = shown;
        winEl.textContent = shown;
      }
      var now = String(idx);
      if (knobEl.__plNow !== now) {
        knobEl.__plNow = now;
        knobEl.setAttribute('aria-valuenow', now);
        knobEl.setAttribute('aria-valuetext', label);
      }
      for (var i = 0; i < scaleItems.length; i++) {
        toggleClass(scaleItems[i], 'is-on', i === idx);
        scaleItems[i].setAttribute('aria-current', i === idx ? 'true' : 'false');
      }
    }

    function select(next, emit) {
      if (opts.length === 0) return false;
      next = ((next % opts.length) + opts.length) % opts.length;
      if (next === idx) return false;
      idx = next;
      render();
      if (emit && typeof desc.onChange === 'function') desc.onChange(opts[idx].value, idx);
      return true;
    }

    knobEl.addEventListener('click', function (e) {
      if (disabled) return;
      e.preventDefault();
      // A drag that stepped the switch also fires a click on pointerup: swallow it so
      // the release does not bump the value one more option.
      if (suppressClick) { suppressClick = false; return; }
      select(idx + 1, true);
    });

    // Drag to step (up / right = next), the way a detented rotary switch turns. One
    // detent per DETENT px on the dominant axis; the pointer is captured so the drag
    // keeps working outside the 34 px knob. A click without travel still cycles.
    var DETENT = 14;
    var drag = null;
    var suppressClick = false;
    knobEl.addEventListener('pointerdown', function (e) {
      if (disabled) return;
      if (e.pointerType === 'mouse' && e.button !== 0) return;
      e.preventDefault();
      drag = { id: e.pointerId, x: e.clientX, y: e.clientY, applied: 0, moved: false };
      try { knobEl.setPointerCapture(e.pointerId); } catch (err) { /* older engines */ }
      knobEl.classList.add('is-dragging');
      knobEl.focus({ preventScroll: true });
    });
    knobEl.addEventListener('pointermove', function (e) {
      if (!drag || e.pointerId !== drag.id) return;
      var dy = drag.y - e.clientY;
      var dx = e.clientX - drag.x;
      if (dy === 0 && dx === 0) return;
      var travel = Math.abs(dy) >= Math.abs(dx) ? dy : dx;
      if (Math.abs(travel) >= 3) drag.moved = true;
      var steps = Math.trunc(travel / DETENT);
      if (steps !== drag.applied) {
        var delta = steps - drag.applied;
        drag.applied = steps;
        select(idx + delta, true);
      }
    });
    function endDrag(e) {
      if (!drag || (e && e.pointerId !== drag.id)) return;
      try { knobEl.releasePointerCapture(drag.id); } catch (err) { /* already released */ }
      knobEl.classList.remove('is-dragging');
      if (drag.moved) {
        suppressClick = true;
        setTimeout(function () { suppressClick = false; }, 0);
      }
      drag = null;
    }
    knobEl.addEventListener('pointerup', endDrag);
    knobEl.addEventListener('pointercancel', endDrag);
    knobEl.addEventListener('wheel', function (e) {
      if (disabled) return;
      var dir = e.deltaY < 0 ? 1 : (e.deltaY > 0 ? -1 : 0);
      if (!dir) return;
      e.preventDefault();
      select(idx + dir, true);
    }, { passive: false });

    // The value window is the largest hit area of a small switch: click cycles too.
    winEl.addEventListener('click', function (e) {
      e.stopPropagation();
      if (disabled) return;
      select(idx + 1, true);
    });

    knobEl.addEventListener('keydown', function (e) {
      if (disabled) return;
      var next = null;
      switch (e.key) {
        case 'ArrowUp':
        case 'ArrowRight':
          next = idx + 1; break;
        case 'ArrowDown':
        case 'ArrowLeft':
          next = idx - 1; break;
        case 'Home':
          next = 0; break;
        case 'End':
          next = opts.length - 1; break;
        default:
          return;
      }
      e.preventDefault();
      e.stopPropagation();
      select(next, true);
    });

    function applyDisabled() {
      if (disabled) {
        knobEl.setAttribute('aria-disabled', 'true');
        knobEl.setAttribute('tabindex', '-1');
        knobEl.classList.add('is-disabled');
        if (scaleEl) toggleClass(scaleEl, 'is-disabled', true);
      } else {
        knobEl.removeAttribute('aria-disabled');
        knobEl.setAttribute('tabindex', '0');
        knobEl.classList.remove('is-disabled');
        if (scaleEl) toggleClass(scaleEl, 'is-disabled', false);
      }
    }

    var handle = {
      el: wrap,
      knobEl: knobEl,
      winEl: winEl,
      getValue: function () { return opts[idx].value; },
      getIndex: function () { return idx; },
      setValue: function (v) {
        var next = resolveIndex(opts, v);
        if (next === idx) return false;
        idx = next;
        render();
        return true;
      },
      setIndex: function (i) {
        i = clamp(num(i, idx), 0, opts.length - 1);
        if (i === idx) return false;
        idx = i;
        render();
        return true;
      },
      setDisabled: function (b) { disabled = !!b; applyDisabled(); return handle; },
      focus: function () { knobEl.focus(); return handle; }
    };

    applyDisabled();
    render();
    return handle;
  }

  /* -------------------------------- rocker -------------------------------- */
  function rocker(desc) {
    desc = desc || {};
    var opts = normalizeOptions(desc.options);
    if (!opts.length) opts = [{ label: '', value: '' }];
    var idx = resolveIndex(opts, desc.value);
    var disabled = !!desc.disabled;

    var root = el('span', 'pl-rocker');
    root.setAttribute('role', 'group');
    if (desc.label) root.setAttribute('aria-label', String(desc.label));
    if (desc.id) root.setAttribute('data-param', String(desc.id));

    var buttons = [];
    for (var i = 0; i < opts.length; i++) {
      var b = el('button', 'pl-rb', opts[i].label);
      b.type = 'button';
      if (disabled) b.disabled = true;
      (function (index) {
        b.addEventListener('click', function () {
          if (disabled) return;
          select(index, true);
        });
        b.addEventListener('keydown', function (e) {
          if (disabled) return;
          var next = null;
          if (e.key === 'ArrowRight' || e.key === 'ArrowDown') next = index + 1;
          else if (e.key === 'ArrowLeft' || e.key === 'ArrowUp') next = index - 1;
          if (next === null) return;
          e.preventDefault();
          e.stopPropagation();
          next = ((next % opts.length) + opts.length) % opts.length;
          if (!select(next, true)) return;
          // A handler that switched surfaces hid this rocker: never focus a button that
          // is no longer visible (the surface switch moves focus to the new rocker).
          if (buttons[next].offsetParent !== null) buttons[next].focus();
        });
      })(i);
      buttons.push(b);
      root.appendChild(b);
    }

    function render() {
      for (var i = 0; i < buttons.length; i++) {
        var on = i === idx;
        toggleClass(buttons[i], 'is-on', on);
        buttons[i].setAttribute('aria-pressed', on ? 'true' : 'false');
        buttons[i].setAttribute('tabindex', on ? '0' : '-1');
      }
    }

    function select(next, emit) {
      next = ((next % opts.length) + opts.length) % opts.length;
      if (next === idx) return false;
      var prev = idx;
      idx = next;
      render();
      if (emit && typeof desc.onChange === 'function') {
        // A refusing handler (`false`) keeps the visual state on the old option.
        if (desc.onChange(opts[idx].value, idx) === false) {
          idx = prev;
          render();
          return false;
        }
      }
      return true;
    }

    var handle = {
      el: root,
      getValue: function () { return opts[idx].value; },
      getIndex: function () { return idx; },
      setValue: function (v) {
        var next = resolveIndex(opts, v);
        if (next === idx) return false;
        idx = next;
        render();
        return true;
      },
      setIndex: function (i) {
        i = clamp(num(i, idx), 0, opts.length - 1);
        if (i === idx) return false;
        idx = i;
        render();
        return true;
      },
      setDisabled: function (b) {
        disabled = !!b;
        for (var i = 0; i < buttons.length; i++) buttons[i].disabled = disabled;
        return handle;
      },
      focus: function () { buttons[idx].focus(); return handle; }
    };

    render();
    return handle;
  }

  /* -------------------------------- keycap -------------------------------- */
  function keycap(desc) {
    desc = desc || {};
    var hasState = desc.on !== undefined && desc.on !== null;
    var on = !!desc.on;
    var disabled = !!desc.disabled;
    var btn = el('button', 'pl-key');
    btn.type = 'button';
    if (desc.className) {
      var extra = String(desc.className).split(/\s+/);
      for (var i = 0; i < extra.length; i++) if (extra[i]) btn.classList.add(extra[i]);
    }
    if (desc.id) btn.setAttribute('data-command', String(desc.id));

    var labelEl = el('span', 'pl-key-label', desc.label != null ? desc.label : '');
    btn.appendChild(labelEl);
    var subEl = null;
    if (desc.sub !== undefined && desc.sub !== null && desc.sub !== '') {
      subEl = el('i', 'pl-key-sub', desc.sub);
      btn.appendChild(subEl);
    }

    function render() {
      toggleClass(btn, 'is-on', on);
      if (hasState) btn.setAttribute('aria-pressed', on ? 'true' : 'false');
    }

    function setOn(b) {
      on = !!b;
      render();
      return handle;
    }

    btn.addEventListener('click', function (e) {
      if (disabled) return;
      if (typeof desc.onClick === 'function') {
        desc.onClick(handle, e);
      } else if (hasState) {
        on = !on;
        render();
      }
    });

    var handle = {
      el: btn,
      setOn: setOn,
      getOn: function () { return on; },
      toggle: function () { return setOn(!on); },
      setDisabled: function (b) {
        disabled = !!b;
        btn.disabled = disabled;
        return handle;
      },
      setLabel: function (text) {
        labelEl.textContent = String(text);
        return handle;
      },
      focus: function () { btn.focus(); return handle; }
    };

    if (disabled) btn.disabled = true;
    render();
    return handle;
  }

  /* ---------------------------------- lcd --------------------------------- */
  function lcd(desc) {
    desc = desc || {};
    var root = el('div', 'pl-lcd');
    var keyEl = el('span', 'pl-lk');
    var valWrap = el('span', 'pl-lv');
    var valEl = el('span', 'pl-lv-t');
    var rightEl = el('span', 'pl-lr');
    valWrap.appendChild(valEl);
    root.appendChild(keyEl);
    root.appendChild(valWrap);
    root.appendChild(rightEl);

    var curKey = '';
    var curValue = '';
    var curRight = '';
    var lastKey = null;
    var lastVal = null;
    var lastRight = null;
    var editing = false;
    var inputEl = null;
    var defaultCommit = typeof desc.onCommit === 'function' ? desc.onCommit : null;
    var defaultCancel = typeof desc.onCancel === 'function' ? desc.onCancel : null;
    // Handlers of the current entry session. `typeValue` may override them for one
    // session; the reset at the end of `finishEdit` keeps a session's callback from
    // becoming the click-to-edit handler of every later edit.
    var commitHandler = defaultCommit;
    var cancelHandler = defaultCancel;
    var editable = desc.editable !== false;
    // Where keyboard-driven edits return focus to (a knob that opened the editor, else
    // null = the LCD itself when it is focusable).
    var sessionFocus = null;

    function setKey(text) {
      var s = text == null ? '' : String(text);
      curKey = s;
      if (s !== lastKey) {
        lastKey = s;
        keyEl.textContent = s;
      }
    }

    function setValueDisplay(text) {
      var s = text == null ? '' : String(text);
      curValue = s;
      if (s !== lastVal) {
        lastVal = s;
        valEl.textContent = s;
      }
    }

    function setRight(text) {
      var s = text == null ? '' : String(text);
      curRight = s;
      if (s !== lastRight) {
        lastRight = s;
        rightEl.textContent = s;
      }
    }

    function setText(text) {
      var s = text == null ? '' : String(text);
      var i = s.indexOf(' ');
      if (i < 0) {
        setKey(s);
        setValueDisplay('');
      } else {
        setKey(s.slice(0, i));
        setValueDisplay(s.slice(i + 1));
      }
      return handle;
    }

    if (desc.key !== undefined || desc.value !== undefined) {
      setKey(desc.key != null ? desc.key : '');
      setValueDisplay(desc.value != null ? desc.value : '');
      if (desc.text && desc.value === undefined) setText(desc.text);
    } else if (desc.text !== undefined) {
      setText(desc.text);
    }
    if (desc.right !== undefined) setRight(desc.right);

    function fitInput() {
      if (!inputEl) return;
      // Grow with the typed text: a long value used to scroll inside a 5-ch window.
      var n = Math.max(4, Math.min(32, inputEl.value.length));
      inputEl.style.width = (n + 1) + 'ch';
    }

    function startEdit(initial) {
      if (editing) return;
      var start = initial === undefined || initial === null ? curValue : String(initial);
      editing = true;
      root.classList.add('is-editing');
      inputEl = el('input', 'pl-lcd-in');
      inputEl.type = 'text';
      inputEl.spellcheck = false;
      inputEl.setAttribute('autocomplete', 'off');
      inputEl.setAttribute('aria-label', (curKey || 'value') + ' value');
      inputEl.value = start;
      inputEl.style.width = (Math.max(Math.min(start.length, 32), 4) + 1) + 'ch';
      valEl.style.display = 'none';
      valWrap.appendChild(inputEl);
      inputEl.focus();
      inputEl.select();

      inputEl.addEventListener('keydown', onKeyDown);
      inputEl.addEventListener('blur', onBlur);
      inputEl.addEventListener('input', fitInput);
    }

    function onKeyDown(e) {
      e.stopPropagation();
      if (e.key === 'Enter') {
        e.preventDefault();
        finishEdit(true, true);
      } else if (e.key === 'Escape') {
        e.preventDefault();
        finishEdit(false, true);
      }
    }

    function onBlur() {
      if (editing) finishEdit(false, false);
    }

    function finishEdit(commit, refocus) {
      if (!editing) return;
      editing = false;
      var raw = inputEl.value;
      inputEl.removeEventListener('keydown', onKeyDown);
      inputEl.removeEventListener('blur', onBlur);
      inputEl.removeEventListener('input', fitInput);
      var input = inputEl;
      inputEl = null;
      root.classList.remove('is-editing');
      valEl.style.display = '';
      input.remove();
      if (commit) {
        var res;
        if (commitHandler) res = commitHandler(raw);
        if (res !== false) setValueDisplay(raw);
      } else if (cancelHandler) {
        cancelHandler();
      }
      commitHandler = defaultCommit;
      cancelHandler = defaultCancel;
      // Keyboard commit/cancel returns focus to the editor's owner (the knob that opened
      // it, else the LCD when focusable) instead of letting it fall to <body>.
      var owner = sessionFocus;
      sessionFocus = null;
      if (refocus) {
        var target = typeof owner === 'function' ? owner() : owner;
        if (!target && root.hasAttribute('tabindex')) target = root;
        if (target && typeof target.focus === 'function') target.focus();
      }
    }

    root.addEventListener('click', function () {
      if (editing || !editable) return;
      sessionFocus = null;
      startEdit(curValue);
    });

    function typeValue(opts) {
      opts = opts || {};
      if (editing) finishEdit(false, false);
      sessionFocus = opts.refocus || null;
      if (typeof opts.onCommit === 'function') commitHandler = opts.onCommit;
      else if (opts.onCommit === null) commitHandler = null;
      else commitHandler = defaultCommit;
      if (opts.onCancel !== undefined) {
        cancelHandler = typeof opts.onCancel === 'function' ? opts.onCancel : null;
      } else {
        cancelHandler = defaultCancel;
      }
      startEdit(opts.initial !== undefined ? opts.initial : curValue);
      return handle;
    }

    var handle = {
      el: root,
      keyEl: keyEl,
      valueEl: valEl,
      rightEl: rightEl,
      setText: setText,
      setKey: setKey,
      setValue: setValueDisplay,
      setRight: setRight,
      getText: function () { return curKey ? (curKey + (curValue ? ' ' + curValue : '')) : curValue; },
      typeValue: typeValue,
      isEditing: function () { return editing; },
      focus: function () { root.focus(); return handle; }
    };

    if (desc.editable === false) root.style.cursor = 'default';
    return handle;
  }

  /* --------------------------------- panel -------------------------------- */
  function chipSpec(chip) {
    if (chip === undefined || chip === null || chip === false) return null;
    if (typeof chip === 'string') {
      var label = chip;
      var kind = /^scr/i.test(chip) ? 'scr' : 'sig';
      return { label: label, kind: kind };
    }
    if (typeof chip === 'object') {
      var k = chip.kind === 'scr' || /^scr/i.test(String(chip.label || '')) ? 'scr' : 'sig';
      return { label: chip.label != null ? String(chip.label) : '', kind: k };
    }
    return null;
  }

  function makeChip(chip) {
    var spec = chipSpec(chip);
    if (!spec) return null;
    var node = el('span', 'pl-dom pl-dom--' + spec.kind, spec.label);
    return node;
  }

  function panel(desc) {
    desc = desc || {};
    var sec = el('section', 'pl-panel');
    if (desc.className) {
      var extra = String(desc.className).split(/\s+/);
      for (var i = 0; i < extra.length; i++) if (extra[i]) sec.classList.add(extra[i]);
    }
    if (desc.id) sec.id = String(desc.id);

    var header = null;
    var h2 = null;
    var titleText = null;
    var chipEl = null;
    var errorChip = false;

    function buildHeader() {
      header = el('header', 'pl-ph');
      h2 = el('h2');
      if (desc.index !== undefined && desc.index !== null && desc.index !== '') {
        h2.appendChild(el('span', 'pl-ix', desc.index));
      }
      titleText = document.createTextNode(desc.title != null ? String(desc.title) : '');
      h2.appendChild(titleText);
      header.appendChild(h2);
      if (desc.chip) {
        chipEl = makeChip(desc.chip);
        if (chipEl) header.appendChild(chipEl);
      }
      sec.appendChild(header);
    }

    if (desc.index !== undefined || desc.title !== undefined) buildHeader();
    appendChildren(sec, desc.children);

    function ensureHeader() {
      if (header) return;
      buildHeader();
      if (sec.firstChild !== header) sec.insertBefore(header, sec.firstChild);
    }

    var handle = {
      el: sec,
      add: function (node) { sec.appendChild(node); return node; },
      setTitle: function (text) {
        ensureHeader();
        titleText.textContent = String(text);
        return handle;
      },
      setChip: function (chip) {
        ensureHeader();
        var next = makeChip(chip);
        if (chipEl) chipEl.remove();
        chipEl = next;
        errorChip = false;
        if (chipEl) header.appendChild(chipEl);
        return handle;
      },
      setError: function (b) {
        var on = !!b;
        toggleClass(sec, 'is-error', on);
        if (on && !chipEl) {
          ensureHeader();
          chipEl = makeChip('ERROR');
          errorChip = Boolean(chipEl);
          if (chipEl) header.appendChild(chipEl);
        } else if (!on && chipEl && errorChip) {
          // Clearing the error removes the chip it added (a descriptor chip stays).
          chipEl.remove();
          chipEl = null;
          errorChip = false;
        }
        return handle;
      }
    };
    return handle;
  }

  /* -------------------------------- strip --------------------------------- */
  function strip(desc) {
    desc = desc || {};
    var rows = Array.isArray(desc.rows) ? desc.rows : (desc.rows ? [desc.rows] : []);
    var wrap = el('div', 'pl-strips' + (desc.recessed ? ' pl-recess' : ''));
    var values = [];

    for (var r = 0; r < rows.length; r++) {
      var row = rows[r];
      var rowEl = el('div', 'pl-strip');
      if (Array.isArray(row)) {
        for (var c = 0; c < row.length; c++) {
          var cell = row[c];
          var isLast = c === row.length - 1 && row.length > 1;
          var cellEl = el('span', isLast ? 'pl-strip-val' : 'pl-strip-label');
          if (cell && typeof cell === 'object' && !cell.nodeType) {
            appendContent(cellEl, cell.cells !== undefined ? cell.cells : (cell.text !== undefined ? cell.text : cell.value));
          } else {
            appendContent(cellEl, cell);
          }
          rowEl.appendChild(cellEl);
          if (isLast) values.push(cellEl);
        }
      } else if (row && typeof row === 'object') {
        var lab = el('span', 'pl-strip-label');
        appendContent(lab, row.label !== undefined ? row.label : row.cells);
        rowEl.appendChild(lab);
        var val = el('span', 'pl-strip-val');
        appendContent(val, row.value !== undefined ? row.value : '');
        rowEl.appendChild(val);
        values.push(val);
      } else {
        rowEl.appendChild(el('span', 'pl-strip-label', row));
      }
      wrap.appendChild(rowEl);
    }

    var handle = {
      el: wrap,
      setValue: function (index, valNode) {
        if (!values[index]) return handle;
        var node = values[index];
        if (valNode && valNode.nodeType) {
          node.textContent = '';
          node.appendChild(valNode);
        } else {
          var text = valNode == null ? '' : String(valNode);
          if (node.textContent !== text) node.textContent = text;
        }
        return handle;
      }
    };
    return handle;
  }

  /* ------------------------------ screen inset ---------------------------- */
  function screenInset(desc) {
    desc = desc || {};
    var p = panel({
      id: desc.id,
      index: desc.index,
      title: desc.title,
      chip: desc.chip !== undefined ? desc.chip : (desc.title ? 'SCREEN' : undefined),
      children: []
    });
    p.el.classList.add('pl-panel--scr');
    var capText = desc.caption !== undefined ? desc.caption : 'PREVIEW ONLY \u00b7 NEVER IN THE AUDIO';
    var capEl = null;

    function setCaption(text) {
      var s = text == null ? '' : String(text);
      if (!capEl) {
        if (!s) return p;
        capEl = el('div', 'pl-scrflag');
        p.el.insertBefore(capEl, p.el.children[desc.title || desc.index ? 1 : 0] || null);
      }
      if (capEl.textContent !== s) capEl.textContent = s;
      return p;
    }

    if (capText) setCaption(capText);
    appendChildren(p.el, desc.children);
    p.setCaption = setCaption;
    return p;
  }

  /* ---------------------------------- crt --------------------------------- */
  function crt(desc) {
    desc = desc || {};
    var size = num(desc.size, 512);
    var root = el('div', 'pl-crt ' + (size < 400 ? 'pl-crt--sm' : 'pl-crt--lg'));
    root.style.setProperty('--pl-crt-size', size + 'px');

    var bezel = el('div', 'pl-bezel');
    var glass = el('div', 'pl-glass');
    if (desc.src) {
      var img = document.createElement('img');
      img.src = String(desc.src);
      img.alt = desc.alt != null ? String(desc.alt) : '';
      glass.appendChild(img);
    }
    appendChildren(glass, desc.children);
    bezel.appendChild(glass);

    var chin = el('div', 'pl-chin');
    var leftEl = el('span');
    var rightEl = el('span');
    chin.appendChild(leftEl);
    chin.appendChild(rightEl);
    bezel.appendChild(chin);
    root.appendChild(bezel);

    var chinSpec = desc.chin && typeof desc.chin === 'object' ? desc.chin : null;
    var leftText = desc.chinLeft !== undefined ? desc.chinLeft : (chinSpec ? chinSpec.left : '');
    var rightText = desc.chinRight !== undefined ? desc.chinRight : (chinSpec ? chinSpec.right : '');
    var lastLeft = null;
    var lastRight = null;

    function setChin(left, right) {
      var l = left == null ? '' : String(left);
      var r = right == null ? '' : String(right);
      if (l !== lastLeft) { lastLeft = l; leftEl.textContent = l; }
      if (r !== lastRight) { lastRight = r; rightEl.textContent = r; }
      return handle;
    }

    var handle = {
      el: root,
      bezel: bezel,
      glass: glass,
      chin: chin,
      setChin: setChin
    };
    setChin(leftText, rightText);
    return handle;
  }

  /* ------------------------------ status strip ---------------------------- */
  function statusStrip(desc) {
    desc = desc || {};
    var root = el('footer', 'pl-status');
    var msg = el('span', 'pl-status-msg');
    var ledEl = null;
    var mutedEl = null;
    if (desc.led) {
      ledEl = el('i', 'pl-led pl-led--red is-on');
      msg.appendChild(ledEl);
    }
    if (desc.muted) {
      mutedEl = el('span', 'pl-muted', 'MUTED');
      msg.appendChild(mutedEl);
    }
    var msgText = el('span', 'pl-status-text');
    msg.appendChild(msgText);
    root.appendChild(msg);

    var lastMsg = null;
    function setMessage(text) {
      var s = text == null ? '' : String(text);
      if (s === lastMsg) return handle;
      lastMsg = s;
      msgText.textContent = '';
      var sep = s.indexOf(' \u00b7 ');
      if (desc.boldLead !== false && sep > 0) {
        msgText.appendChild(el('b', null, s.slice(0, sep)));
        msgText.appendChild(document.createTextNode(s.slice(sep)));
      } else {
        msgText.textContent = s;
      }
      return handle;
    }
    setMessage(desc.message !== undefined ? desc.message : '');

    if (desc.legend !== false) {
      var leg = el('span', 'pl-leg');
      var labels = desc.legend && typeof desc.legend === 'object' ? desc.legend : {};
      var sigLabel = labels.signal !== undefined ? String(labels.signal) : 'SIGNAL \u00b7 IN THE AUDIO';
      var scrLabel = labels.screen !== undefined ? String(labels.screen) : 'SCREEN \u00b7 PREVIEW ONLY';
      leg.appendChild(el('i', 'pl-d pl-d--sig'));
      leg.appendChild(document.createTextNode(sigLabel));
      leg.appendChild(el('i', 'pl-d pl-d--scr'));
      leg.appendChild(document.createTextNode(scrLabel));
      root.appendChild(leg);
    }

    var fileEl = null;
    if (desc.file) {
      fileEl = el('span', 'pl-file', desc.file);
      root.appendChild(fileEl);
    }
    var tempoEl = null;
    if (desc.tempo) {
      tempoEl = el('span', 'pl-tempo', desc.tempo);
      root.appendChild(tempoEl);
    }

    var handle = {
      el: root,
      setMessage: setMessage,
      setFile: function (text) {
        var s = text == null ? '' : String(text);
        if (!fileEl) {
          if (!s) return handle;
          fileEl = el('span', 'pl-file');
          root.appendChild(fileEl);
        }
        if (fileEl.textContent !== s) fileEl.textContent = s;
        return handle;
      },
      setTempo: function (text) {
        var s = text == null ? '' : String(text);
        if (!tempoEl) {
          if (!s) return handle;
          tempoEl = el('span', 'pl-tempo');
          root.appendChild(tempoEl);
        }
        if (tempoEl.textContent !== s) tempoEl.textContent = s;
        return handle;
      },
      setLed: function (b) {
        if (!ledEl) {
          if (!b) return handle;
          ledEl = el('i', 'pl-led pl-led--red is-on');
          msg.insertBefore(ledEl, msg.firstChild);
        } else {
          toggleClass(ledEl, 'is-on', !!b);
        }
        return handle;
      },
      setMuted: function (b) {
        if (!mutedEl) {
          if (!b) return handle;
          mutedEl = el('span', 'pl-muted', 'MUTED');
          msg.insertBefore(mutedEl, msgText);
        } else {
          if (!b) { mutedEl.remove(); mutedEl = null; }
        }
        return handle;
      }
    };
    return handle;
  }

  window.OWBPlate = {
    version: '1.0.0',
    // Shared exact-entry number parser (whole-string number, single comma decimal): the
    // Rack registry LCD entry uses it too, so every knob reads text the same way.
    parseNumber: parseNumber,
    knob: knob,
    switch: switchControl,
    rocker: rocker,
    keycap: keycap,
    lcd: lcd,
    panel: panel,
    strip: strip,
    screenInset: screenInset,
    crt: crt,
    statusStrip: statusStrip
  };
})();
