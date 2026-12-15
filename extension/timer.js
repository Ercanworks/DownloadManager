// Timers for the series runner: a worker's timers keep their pace while the runner's window
// is in the background (a page's own timers get slowed down to once a minute there).
onmessage = (e) => setTimeout(() => postMessage(e.data.id), e.data.ms);
