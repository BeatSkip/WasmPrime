// `index.html?embed` in a frame: the page around it can plug into the
// calculator's USB port and set the colours. Only for pages of the same origin,
// since the port gives access to everything on the calculator.
//
//   frame -> page   { type: 'prime-ready' }            it runs (also after 'prime-hello')
//   page -> frame   { type: 'prime-hello' }            is it running?
//   page -> frame   { type: 'prime-theme', theme }     'dark' or 'light'
//   page -> frame   { type: 'prime-usb' } + a MessagePort: plug in. On that port:
//     both ways       { report: Uint8Array }           at most 64 bytes
//     calculator      { ready: true }                  the firmware listens
//     calculator      { closed: 'reason' }             restarted, crashed, taken over
//     page            { close: true }                  unplug

export const embedded = window.parent !== window && new URLSearchParams(location.search).has('embed');

function setTheme(theme) {
  document.documentElement.dataset.theme = theme === 'light' ? 'light' : 'dark';
}

/** Before the first paint: compact layout. */
export function prepareEmbed() {
  if (!embedded) return;
  document.documentElement.dataset.embed = '';
  setTheme(new URLSearchParams(location.search).get('theme'));
}

/** Once the calculator runs: offer its USB port to the page around it. */
export function serveEmbed(calc) {
  if (!embedded) return;
  const announce = () => window.parent.postMessage({ type: 'prime-ready' }, location.origin);
  addEventListener('message', (event) => {
    if (event.source !== window.parent || event.origin !== location.origin) return;
    if (event.data?.type === 'prime-hello') announce();
    if (event.data?.type === 'prime-theme') setTheme(event.data.theme);
    if (event.data?.type === 'prime-usb' && event.ports[0]) plug(calc, event.ports[0]);
  });
  announce();
}

function plug(calc, port) {
  let open = true;
  calc.plug({
    onReport: (report) => port.postMessage({ report }),
    onReady: () => port.postMessage({ ready: true }),
    onClose: (reason) => {
      open = false;
      port.postMessage({ closed: reason });
      port.close();
    },
  });
  port.onmessage = ({ data }) => {
    if (!open) return;
    if (data?.close) {
      open = false;
      calc.unplug();
      port.close();
    } else if (data?.report instanceof Uint8Array) {
      calc.sendReport(data.report);
    }
  };
}
