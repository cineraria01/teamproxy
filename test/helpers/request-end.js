// Waiting for a request's end, for tests that read what the proxy wrote after the response (the --log-to file).
// The client's response ends before that file is complete: the file is created first and written in several steps,
// so "the file is there" is not "the file is written" — under load a test that read it once it appeared got half a
// log. createProxyServer calls hooks.onRequestEnd from the request handler's finally, after forwardRequest returned,
// and forwardRequest awaits a streamed response's log (writeStreamRequestLog: written and closed) before it returns.
// So after `ended` resolves, a streamed request's log is complete. Not so for a log flushRequestLog writes (a
// buffered response, a Codex metadata-only log): that write is not awaited, so the request may end before it.
//
//   const end = requestEnds();             // or requestEnds(2) for two requests
//   const proxy = createProxyServer(am, config, end.hooks);
//   ... send the request, read the response ...
//   await end.ended;                       // → the onRequestEnd infos, in order
export function requestEnds(count = 1, hooks = {}) {
  const infos = [];
  let resolve;
  const ended = new Promise(done => { resolve = done; });
  return {
    ended,
    hooks: {
      ...hooks,
      onRequestEnd(reqId, info) {
        hooks.onRequestEnd?.(reqId, info);
        infos.push(info);
        if (infos.length === count) resolve(infos);
      },
    },
  };
}

// A flush hook that holds every log write back by `ms`: proves a test waits for the request's end and not for a
// wall-clock moment (the old 20 × 10 ms poll of the log folder fails behind it).
export const slowLogFlush = ms => ({
  beforeRequestLogFlush: () => new Promise(done => setTimeout(done, ms)),
});
