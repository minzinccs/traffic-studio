(() => {
  'use strict';
  const parse = JSON.parse.bind(JSON), stringify = JSON.stringify.bind(JSON);
  const input = parse(__input);
  const console = Object.freeze({ log() {}, warn() {}, error() {} });
  // The source is a function body: users declare onRequest/onResponse (the
  // snake_case ABI names are accepted too). Nothing is interpolated.
  const scope = new Function(
    'console',
    '"use strict";\n' + __source + '\n;return {' +
      'request: typeof onRequest==="function"?onRequest:(typeof on_request==="function"?on_request:null),' +
      'response: typeof onResponse==="function"?onResponse:(typeof on_response==="function"?on_response:null)' +
    '};'
  )(console);
  const fn = __phase === 'response' ? scope.response : scope.request;
  if (!fn) return stringify({ action: 'continue' });
  const returned = fn(input.request, input.response);
  if (returned && typeof returned.then === 'function') throw Error('Async hooks unsupported');
  return stringify(returned == null ? { action: 'continue' } : returned);
})();
