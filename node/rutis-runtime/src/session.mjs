import { AsyncLocalStorage } from 'node:async_hooks'
import { readFileSync } from 'node:fs'
import { encode, decode } from './codec.mjs'
import { encodeError, decodeError, callSite, bindingError } from './errors.mjs'
import { VALUE_CAPABILITIES, ValueError, base64Decode, base64Encode, bytesOf, checkKeys, checkText, constructedTag, describe, instantFromText, instantText, keyOf, tagOf, undeclared } from './values.mjs'

// Values with behaviour cross by reference, so their identity and state stay
// with the owner: objects with methods and class instances become object
// references. Built-in value types are not objects of this kind, nor are
// the values the SDK constructors make (`rutis.date(…)`, ...).
const builtins = [Date, RegExp, Map, Set, WeakMap, WeakSet, ArrayBuffer, DataView, Error, Promise]
// A plain object marked as a record crosses field by field even when it
// holds functions: a protocol message such as `events.dispatch` (#464).
export const RECORD = Symbol.for('rutis.session.record')
// A leaf plugin (`definePlugin`, the symbol the SDK marks it with) crosses
// as a plugin definition: a `plugin` reference, sent only to a far end that
// declared `plugins` (docs/design-plugin-values-2026-10-25.md §5).
const LEAF_PLUGIN = Symbol.for('rutis.leaf-plugin')
const isPluginDefinition = value => value !== null && typeof value === 'object' && value[LEAF_PLUGIN] === true
// What a call is told that hands this side a plugin definition made in
// another process: only this side's own come back to it (§4.5).
export const PLUGIN_FROM_ELSEWHERE = 'received a plugin definition made in another process, which cannot be used here; pass plain data or a function instead'
// What a test host (the testing tool's `host` endpoint) gets for a plugin
// definition the far end hands over: a handle it hands straight back, never
// a value it could call or read. The marker only tells
// `@arcships/rutis/testing`'s `load` where to route it; what makes it a real
// handle is this session's own tables — the id is one this session was given,
// and handing it back sends it home (docs/design-test-tool-definition-load-*.md).
export const PLUGIN_HANDLE = Symbol.for('rutis.plugin-definition')
const pluginHandle = () => Object.freeze(Object.defineProperty({}, PLUGIN_HANDLE, { value: true }))
// The proxies of objects received from another process (#687): references,
// whatever their shape.
const REMOTE_OBJECTS = new WeakSet()
function isLive(value) {
  if (value === null || typeof value !== 'object' || Array.isArray(value) || ArrayBuffer.isView(value)) return false
  if (REMOTE_OBJECTS.has(value)) return true
  if (builtins.some(type => value instanceof type) || constructedTag(value) || value[RECORD] === true) return false
  const prototype = Object.getPrototypeOf(value)
  if (prototype !== Object.prototype && prototype !== null) return true
  return Object.values(value).some(item => typeof item === 'function')
}
// Whether a value holds a reference or a tagged value (a Date, a Map, ...)
// anywhere: itself, or inside the arrays and plain objects it contains.
// Such plain objects are encoded field by field.
function needsRecord(value, seen = new Set()) {
  if (typeof value === 'function' || value instanceof Promise || isLive(value) || tagOf(value)) return true
  if (value === null || typeof value !== 'object' || seen.has(value)) return false
  if (!Array.isArray(value) && ![Object.prototype, null].includes(Object.getPrototypeOf(value))) return false
  seen.add(value)
  return Object.values(value).some(item => needsRecord(item, seen))
}

const MANIFEST = JSON.parse(readFileSync(new URL('../package.json', import.meta.url), 'utf8'))
// The protocol version this runtime speaks (package.json `rutisProtocol`
// too, which builds check against the rutis-bridge crate): endpoint ids in
// the handshake and the call ids, capabilities, either side calling the
// other.
export const ENDPOINT_PROTOCOL = 5

// Why a far end's protocol version is refused, saying which end to upgrade
// (standard Q6.2.4): this side when the far end is newer, naming the
// package to upgrade here; the far end when it is older, naming its
// implementation when its handshake said.
export function versionMismatch(far, local, implementation) {
  const mismatch = `the far end speaks protocol ${far}, this side ${local}`
  if (typeof far !== 'number' || far === local) return mismatch
  if (far > local) return `${mismatch}: upgrade this side (npm ${MANIFEST.name})`
  const { name, version } = implementation ?? {}
  return typeof name === 'string' && typeof version === 'string'
    ? `${mismatch}: upgrade the far end (${name} ${version})`
    : `${mismatch}: upgrade the far end`
}
// What this implementation supports. `sync-stack`: calls run while it
// waits are stacked on its one thread. It is not reentrant, so it does not
// declare that. `value-<tag>`: it takes all ten tagged values (#308,
// ./values.mjs).
export const CAPABILITIES = ['sync-stack', 'chunked', 'settled-invoke', 'events-batch', ...VALUE_CAPABILITIES]
export const ENDPOINT_ID = /^[a-z0-9-]+$/

// The fields each frame op defines (#635). A field outside them is not a
// session error: a call frame fails only its call, a greeting fails the
// handshake, and `release`/`cancel` ignore the extras (protocol §9).
const FRAME_FIELDS = Object.freeze({
  hello: new Set(['op', 'version', 'endpoint', 'implementation', 'capabilities']),
  invoke: new Set(['op', 'id', 'path', 'target', 'method', 'args', 'sync', 'awaited']),
  call: new Set(['op', 'id', 'path', 'reference', 'method', 'args', 'sync', 'awaited']),
  get: new Set(['op', 'id', 'path', 'reference', 'property', 'sync', 'awaited']),
  await: new Set(['op', 'id', 'path', 'reference', 'sync', 'awaited']),
  return: new Set(['op', 'id', 'value']),
  throw: new Set(['op', 'id', 'error']),
  release: new Set(['op', 'reference', 'count']),
  cancel: new Set(['op', 'id']),
  ack: new Set(['op', 'id']),
})
const FRAME_FIELDS_SETTLED = Object.freeze({
  invoke: new Set(['op', 'id', 'path', 'target', 'method', 'args', 'sync', 'awaited', 'settled']),
  call: new Set(['op', 'id', 'path', 'reference', 'method', 'args', 'sync', 'awaited', 'settled']),
})
const IMPL_FIELDS = new Set(['name', 'version'])
const ERROR_FIELDS = new Set(['name', 'message', 'graph'])
const REF_FIELDS = new Set(['id', 'home', 'kind', 'origin'])
// The field paths a frame carries beyond the ones its op defines. `data`
// values and error graphs are arbitrary JSON and are not inspected.
function unknownFrameFields(frame, allowSettled = false) {
  if (frame === null || typeof frame !== 'object' || Array.isArray(frame)) return []
  const op = typeof frame.op === 'string' ? frame.op : ''
  if (!Object.hasOwn(FRAME_FIELDS, op)) return []
  const allowed = allowSettled && Object.hasOwn(FRAME_FIELDS_SETTLED, op) ? FRAME_FIELDS_SETTLED[op] : FRAME_FIELDS[op]
  const out = []
  let extra
  for (const key in frame) {
    if (Object.hasOwn(frame, key) && !allowed.has(key)) (extra ??= []).push(key)
  }
  if (extra) { extra.sort(); out.push(...extra) }
  if (op === 'hello') unknownObjectFields(frame.implementation, IMPL_FIELDS, 'implementation', out)
  else if (op === 'invoke' || op === 'call' || op === 'get' || op === 'await') unknownValueFields(frame.args, 'args', out)
  else if (op === 'return') unknownValueFields(frame.value, 'value', out)
  else if (op === 'throw') unknownObjectFields(frame.error, ERROR_FIELDS, 'error', out)
  return out
}
function unknownObjectFields(value, allowed, path, out) {
  if (value === null || typeof value !== 'object' || Array.isArray(value)) return
  let extra
  for (const key in value) {
    if (Object.hasOwn(value, key) && !allowed.has(key)) (extra ??= []).push(`${path}.${key}`)
  }
  if (extra) { extra.sort(); out.push(...extra) }
}
// A `WireValue`: `{type, value}`, with further fields only in a reference.
function unknownValueFields(value, path, out) {
  if (value === null || typeof value !== 'object' || Array.isArray(value)) return
  let extra
  for (const key in value) {
    if (Object.hasOwn(value, key) && key !== 'type' && key !== 'value') (extra ??= []).push(`${path}.${key}`)
  }
  if (extra) { extra.sort(); out.push(...extra) }
  if (typeof value.type !== 'string' || !Object.hasOwn(value, 'value')) return
  if (value.type === 'data' || value.type === 'undefined' || value.type === 'signal') return
  const content = value.value
  switch (value.type) {
    case 'list':
    case 'set':
      if (Array.isArray(content)) content.forEach((item, index) => unknownValueFields(item, `${path}.value[${index}]`, out))
      break
    case 'map':
      if (Array.isArray(content)) content.forEach((pair, index) => {
        if (Array.isArray(pair)) pair.forEach((item, part) => unknownValueFields(item, `${path}.value[${index}][${part}]`, out))
      })
      break
    case 'record':
      if (content !== null && typeof content === 'object' && !Array.isArray(content)) {
        for (const [name, item] of Object.entries(content).sort(([a], [b]) => a < b ? -1 : a > b ? 1 : 0)) unknownValueFields(item, `${path}.value.${name}`, out)
      }
      break
    case 'reference':
      unknownObjectFields(content, REF_FIELDS, `${path}.value`, out)
      break
  }
}
const quotedFields = fields => fields.map(field => `"${field}"`).join(', ')
// The error a call gets when its frame carried a field this side does not
// know (#635): code `bad-frame`, data `{op, fields}`.
const badFrame = (op, fields) => bindingError('bad-frame', `unknown field ${quotedFields(fields)} in ${op}`, { op, fields })

// What a far end's hello says of it, or why it is refused:
// an error whose `category` says what it means for a link or a dialer
// (incompatible: stop; auth-rejected: retry slowly). `endpoint` is this
// side's ({ local, expected?, verified? }).
export function greetingOf(frame, endpoint) {
  const fail = (category, message) => Object.assign(new Error(message), { category })
  // Unknown fields are not a session error (#635): the greeting fails.
  const ignored = unknownFrameFields(frame)
  if (ignored.length) throw fail('incompatible', `incompatible session: unknown field ${quotedFields(ignored)} in hello`)
  if (frame.version !== ENDPOINT_PROTOCOL) throw fail('incompatible', `incompatible session: ${versionMismatch(frame.version, ENDPOINT_PROTOCOL, frame.implementation)}`)
  const far = frame.endpoint
  if (typeof far !== 'string' || !ENDPOINT_ID.test(far)) throw fail('incompatible', 'incompatible session: the far end named no valid endpoint')
  for (const [whose, expected] of [['verified', endpoint.verified], ['expected', endpoint.expected]]) {
    if (expected !== undefined && expected !== far) throw fail('auth-rejected', `endpoint mismatch: the far end greeted as ${far}, but ${expected} is the ${whose} endpoint`)
  }
  if (far === endpoint.local) throw fail('auth-rejected', `endpoint mismatch: the far end greeted as this endpoint (${far})`)
  const capabilities = Array.isArray(frame.capabilities) ? frame.capabilities : []
  return { endpoint: far, implementation: frame.implementation, capabilities }
}

// How deep a value crossing a session may nest (#279): each array or
// object is a level, so 64 nested arrays cross and 65 do not; a call's
// argument list is not a level. A deeper value fails its own call here,
// before it is sent; the session goes on.
export const MAX_DEPTH = 64
// Why a value cannot cross, in `data.reason` (design §4.2, a closed set): the
// sentence is rutis's own, and the reason is what a program reads.
export const REASONS = ['non-finite', 'cycle', 'too-deep', 'type', 'tag', 'limit']
const why = (error, reason) => Object.assign(error, { reason })
const tooDeep = () => why(new RangeError(`the value nests deeper than ${MAX_DEPTH} levels`), 'too-deep')
const cyclic = () => why(new TypeError('the value holds itself (a cycle)'), 'cycle')
const notFinite = value => why(new TypeError(`the number ${Number.isNaN(value) ? 'NaN' : value > 0 ? 'Infinity' : '-Infinity'} is not finite`), 'non-finite')
// A value of a kind that does not cross: a symbol, a class instance where
// plain data was expected.
const kind = value => why(new TypeError(`a ${value?.constructor?.name ?? typeof value} cannot cross between processes`), 'type')

// The largest message either way, as the channels take it: 16 MiB. A frame
// over it fails its own call here, before it is sent; the channel would
// end on it (#675).
export const MAX_MESSAGE = 16 * 1024 * 1024
const MIB = 1024 * 1024
// The most one `chunk` frame carries before base64, and the default most a
// chunked transfer carries once reassembled (#1361): 8 MiB a slice, 256 MiB a
// frame. A smaller `maxMessage` shrinks the slice, so a chunk frame always
// fits the channel that carries it. A host raises or lowers `maxTransfer` per
// session, or in `RUTIS_MAX_TRANSFER` for a deployment; never unlimited.
export const CHUNK_SIZE = 8 * 1024 * 1024
export const DEFAULT_MAX_TRANSFER = 256 * 1024 * 1024
const MAX_TRANSFER_ENV = 'RUTIS_MAX_TRANSFER'
const FRAME_ROOM = 256
const chunkSize = limit => Math.min(Math.max(Math.floor((limit - FRAME_ROOM) / 4) * 3, 0), CHUNK_SIZE)
// The environment's cap, or the default; an invalid value ends the runtime's
// startup naming the variable and what it expected.
const maxTransferFromEnvironment = () => {
  const value = process.env[MAX_TRANSFER_ENV]
  if (value === undefined) return DEFAULT_MAX_TRANSFER
  const bytes = Number(value)
  if (!Number.isSafeInteger(bytes) || bytes <= 0) throw new Error(`${MAX_TRANSFER_ENV} ${JSON.stringify(value)}: expected a positive number of bytes`)
  return bytes
}
// Reassembled frames are UTF-8 JSON bytes: decoded strictly, like a message
// off the channel. A replacement character would make a malformed frame
// look valid.
const UTF8 = new TextDecoder('utf-8', { fatal: true, ignoreBOM: true })
export const overLimit = (size, limit) => `the message would be ${size} bytes, over the limit of ${limit} bytes${limit % MIB === 0 ? ` (${limit / MIB} MiB)` : ''}`
// A frame's size in UTF-8, counted only when it may be over `limit`: a
// UTF-16 code unit takes at most 3 bytes.
const sizeOver = (text, limit) => text.length * 3 <= limit ? 0 : Buffer.byteLength(text)
// What a call is, for messages: `service.method` for an invocation (its
// target without a `host:` prefix or a scope label), the method alone for a
// control call, `a function` for a call of a function reference.
export function describeCall(op, { target, method, property } = {}, described) {
  if (described) return described
  if (op === 'invoke') {
    const service = String(target).replace(/^host:/, '').split('\0')[0]
    return service ? `${service}.${method}` : method
  }
  if (op === 'call') return method === undefined ? 'a function' : `the method ${method}`
  if (op === 'get') return `the property ${property}`
  return 'an awaited result'
}
// `error`, thrown encoding argument `index` (or the result) of `call`, as a
// new error saying which, the thrown one its cause. Never changed in place:
// a getter run while encoding may throw one error many times, or a frozen
// one.
// `<svc>.<m>: argument 2 cannot be sent: <why>` (§4.3, as rutis-bridge says it).
const cannotSend = (call, what) => call ? `${call}: ${what} cannot be sent` : `${what} cannot be sent`
const ofArgument = (error, index, call) => prefixed(error, cannotSend(call, `argument ${index + 1}`), { part: 'argument', argument: index + 1 })
const ofResult = (error, call) => prefixed(error, cannotSend(call, 'the result'), { part: 'result' })
// An event's payload that cannot be sent (design §4.6, D7): the event's
// name says which emission, `part` is `payload`.
const ofPayload = (error, name) => prefixed(error, `the payload of ${name} cannot be sent`, { part: 'payload' })
// A value that cannot be sent, as every language says it (§4.3): code
// `bad-value`, data `{ part, argument?, limit? }` (`part`: argument,
// arguments, result or error; `limit`: the message limit in bytes).
const badValue = (error, data) => Object.assign(error, { code: 'bad-value', data })
// The classes a value error of this side is: it keeps its class, any other
// thrown value is wrapped in an Error.
const VALUE_ERRORS = [ValueError, RangeError, TypeError]
function prefixed(error, what, data) {
  let said
  try { said = error instanceof Error ? error.message : String(error) } catch { said = 'a value that cannot be shown was thrown' }
  const Class = VALUE_ERRORS.find(type => error?.constructor === type) ?? Error
  const refused = new Class(`${what}: ${said}`, { cause: error })
  if (!data) return refused
  const carried = error?.reason
  return badValue(refused, carried ? { ...data, reason: carried } : data)
}
// A class instance's class name, for messages: none for a plain object.
const classOf = value => {
  const prototype = Object.getPrototypeOf(value)
  const name = prototype && prototype !== Object.prototype ? prototype.constructor?.name : undefined
  return typeof name === 'string' && name && name !== 'Object' ? name : undefined
}
// The methods an object passed by reference has: its own and inherited
// function-valued properties, not `constructor` nor Object's own, a field
// hiding an inherited method of its name; sorted.
export function methodsOf(value) {
  const names = new Set(), seen = new Set()
  for (let at = value; at && at !== Object.prototype; at = Object.getPrototypeOf(at)) {
    for (const name of Object.getOwnPropertyNames(at)) {
      if (seen.has(name)) continue
      seen.add(name)
      if (name === 'constructor') continue
      const descriptor = Object.getOwnPropertyDescriptor(at, name)
      if (typeof descriptor?.value === 'function') names.add(name)
    }
  }
  return [...names].sort()
}
// A call of `method` on `value` (an object passed by reference) that it has
// no method of: what the caller is told (#687 §八), code `no-method`, data
// `{ object, method, methods }` (`object`: its class, null for a plain one).
// `found`: what `value[method]` is, read once by the caller.
export function noMethod(value, method, found) {
  const object = classOf(value) ?? null, methods = methodsOf(value)
  const listed = methods.length ? `methods: ${methods.join(', ')}` : 'no methods'
  const field = found !== undefined && typeof found !== 'function'
    ? ` (${method} is a field; objects passed by reference expose only their methods)` : ` (${listed})`
  const error = new TypeError(`${object ?? 'the object'} has no method ${method}${field}`)
  return Object.assign(error, { code: 'no-method', data: { object, method, methods } })
}
// A received function (design §4.7, D8): it shows where it came from, and
// never the runtime's own source — `String(fn)` and `util.inspect` both say
// `<function of another process>`.
function remoteFunction(call) {
  Object.defineProperty(call, 'toString', { value: () => REMOTE_FUNCTION })
  Object.defineProperty(call, INSPECT, { value: () => REMOTE_FUNCTION })
  return call
}

// What a received object (a proxy) shows as, and the names that are not
// its methods: `then` (so awaiting a proxy gives the proxy), the
// conversions, and symbols.
const REMOTE = '<object of another process>'
const REMOTE_FUNCTION = '<function of another process>'
const REMOTE_RESULT = '<asynchronous result of another process>'
const NOT_METHODS = new Set(['then', 'toJSON', 'toString', 'valueOf'])
const INSPECT = Symbol.for('nodejs.util.inspect.custom')

// What plain data may hold (design §4.4): a number that is finite, no
// symbols, the containers of plain data, and no cycle; a cycle is asked
// before the depth, so a value that holds itself says so (D3).
function checkData(value, seen = new Set(), depth = 0) {
  // A function crosses by reference (the branch above), so one that reaches
  // here is plain data's neighbour and does not cross; a symbol never does.
  if (value === undefined) return true
  if (typeof value === 'function') throw why(new TypeError('a function cannot cross between processes'), 'type')
  if (typeof value === 'symbol') throw why(new TypeError('a symbol cannot cross between processes'), 'type')
  if (typeof value === 'number') { if (!Number.isFinite(value)) throw notFinite(value); return false }
  if (value === null || typeof value !== 'object') return false
  if (seen.has(value)) throw cyclic()
  if (depth >= MAX_DEPTH) throw tooDeep()
  if (!Array.isArray(value) && ![Object.prototype, null].includes(Object.getPrototypeOf(value))) throw new TypeError(`a ${value.constructor?.name ?? 'value'} cannot cross between processes: pass plain data instead`)
  seen.add(value)
  let hasUndefined = false
  if (Array.isArray(value)) {
    for (let i = 0; i < value.length; i++) if (checkData(value[i], seen, depth + 1)) hasUndefined = true
  } else {
    for (const key in value) if (Object.hasOwn(value, key) && checkData(value[key], seen, depth + 1)) hasUndefined = true
  }
  seen.delete(value)
  return hasUndefined
}

class RemotePromise extends Promise {
  static get [Symbol.species]() { return Promise }
  #start
  constructor(start) {
    let resolve, reject
    super((a, b) => { resolve = a; reject = b })
    this.#start = () => { this.#start = undefined; start().then(resolve, reject) }
  }
  then(...args) { this.#start?.(); return super.then(...args) }
  toString() { return REMOTE_RESULT }
  [INSPECT]() { return REMOTE_RESULT }
}

// How many synchronous calls this thread is inside of (#932): a wait of ours
// (`#requestSync`) or a call of the far end's that arrived with `sync`. While
// it is above zero nothing else on this thread can run, so a received function
// is called synchronously; outside one it is called asynchronously, as a
// service method is. One counter for the process: the thread is the process's.
let blocking = 0

// One peer is used by both the Cordis runner and the application's Rust client.
// The transport owns I/O; every decoder, reference table and callback stays on
// the owning JS thread, including while a synchronous caller pumps its chain.
export class Session {
  #send; #pump; #dispatch; #abort; #settled; #inline; #holds; #report; #owner; #within; #outgoing; #answersWaiting
  #next = 0; #received = 0; #ref = 0; #pending = new Map(); #sites = new Map(); #exports = new Map(); #identities = new WeakMap()
  #imports = new Map(); #proxies = new WeakMap(); #finalizer
  #closed; #handshake = false; #resolveReady; #rejectReady
  // Call id prefixes: `<endpoint>:`, this side's and the far end's.
  #endpoint; #local; #remote
  #context = new AsyncLocalStorage(); #syncPath; #waiting = []; #unanswered = 0; #queued = new Set()
  // Incoming calls admitted and not answered yet, queued or running; and
  // those a cancel resolved: their result is dropped and no reply follows
  // (protocol 5, #1099).
  #admitted = new Set(); #suppressed = new Set()
  #active = 0; #draining = []
  // AbortControllers for incoming calls that received a signal argument.
  // A signal lives until the call's result settles: a returned Promise keeps
  // it (via its future export), and an `await` frame maps back to the call.
  #signals = new Map(); #decodingFor; #promiseCalls = new WeakMap(); #awaits = new Map()
  // The call a returned Promise is the result of (`service.method`): an
  // await of it whose result cannot be sent names it. And the message limit.
  #resultOf = new WeakMap(); #max; #maxTransfer
  // The transfer a chunked frame is rebuilding, if one is in progress, and
  // this side's transfers (#1361).
  #transfer; #transfers = 0
  // `settled` runs after a call or property read on an exported reference
  // returns (or its Promise settles): the owner may have changed state that
  // invoke dispatch would otherwise observe, such as replaced services.
  // `endpoint` ({ local, expected?, verified?, declare? }): this side's
  // endpoint id, the far end's expected one, and `declare`: capabilities
  // beyond the session's, such as the contract.
  // `report(line, details?)`: where a session-end loss is reported (local
  // emits still queued, #546); a no-op when not configured.
  constructor({ send, pump, dispatch, abort, settled, endpoint, inline, holds, report = () => {}, owner, within, outgoing, answersWaiting = false, maxMessage = MAX_MESSAGE, maxTransfer = maxTransferFromEnvironment() }) {
    this.#send = send; this.#pump = pump; this.#dispatch = dispatch; this.#abort = abort; this.#settled = settled
    // `owner()`: whose code is running now (the runtime's row, #688), kept
    // with each function or object exported; `within(owner, run)` runs a
    // call of it as that owner's.
    this.#owner = typeof owner === 'function' ? owner : () => undefined
    this.#within = typeof within === 'function' ? within : (_owner, run) => run()
    this.#max = maxMessage
    this.#maxTransfer = maxTransfer
    this.#report = typeof report === 'function' ? report : () => {}
    // `inline`: control methods (empty target) run as their frame arrives,
    // in frame order, before the next frame is read, also while a
    // synchronous call waits (`events.on`, `events.off`).
    // `holds(method, args)`: the key of a control call (empty target) that
    // a later call of the same key waits behind, or undefined.
    this.#holds = holds
    // `outgoing()`: told of each asynchronous call this side makes as it
    // goes out; the function it returns is called once its reply comes (or
    // the session ends). A test tool keeps its process running meanwhile.
    this.#outgoing = typeof outgoing === 'function' ? outgoing : undefined
    // `answersWaiting`: while a synchronous call waits, a call the far end
    // waits for synchronously runs too, also of another call chain. Held
    // back, it would wait for this side's call, and this side for it, for
    // ever. Only the test tool's two sessions (the test process's and its
    // driver's), which no host is between to see such a cycle (#987).
    this.#answersWaiting = answersWaiting === true
    this.#inline = new Set(inline ?? [])
    if (!ENDPOINT_ID.test(endpoint?.local)) throw new Error(`invalid endpoint id ${endpoint?.local}`)
    this.#endpoint = endpoint; this.#local = `${endpoint.local}:`
    this.ready = new Promise((resolve, reject) => { this.#resolveReady = resolve; this.#rejectReady = reject })
    this.#finalizer = new FinalizationRegistry(record => this.#release(record))
  }
  start() {
    this.#send(encode({ op: 'hello', version: ENDPOINT_PROTOCOL, endpoint: this.#endpoint.local, implementation: { name: MANIFEST.name, version: MANIFEST.version }, capabilities: [...CAPABILITIES, ...(this.#endpoint.host === true ? ['plugins'] : []), ...(this.#endpoint.declare ?? [])] }))
  }
  // What the far end declared, once it greeted.
  #declared = []
  // What the far end said of itself, once it greeted.
  greeting
  // Handshake failures carry what they mean for a link (`greetingOf`): stop
  // on an incompatible far end, retry slowly on a mismatched identity.
  #greet(frame) {
    this.greeting = greetingOf(frame, this.#endpoint)
    this.#remote = `${this.greeting.endpoint}:`
    this.#declared = this.greeting.capabilities
  }
  supports(capability) { return this.#declared.includes(capability) }
  close(error = new Error('session closed')) {
    if (this.#closed) return
    this.#closed = error; this.#rejectReady(error)
    for (const pending of this.#pending.values()) pending({ ok: false, value: error })
    this.#pending.clear(); this.#sites.clear(); this.#exports.clear(); this.#imports.clear(); this.#queued.clear()
    this.#admitted.clear(); this.#suppressed.clear()
    // A transfer that never reached its last chunk is never dispatched
    // (#1361): the buffer goes with the session.
    this.#transfer = undefined
  }
  // What this side found wrong with the session, if that is what ended it
  // (a frame it refused, say): not a normal end.
  fault
  #fault(error) { if (!this.#closed) this.fault = error; this.close(error); this.#abort?.(error) }
  // A call id in an invocation chain: one of either side's, possibly
  // tagged with the session it came through (`s3/mac:4`).
  #callId(id) {
    if (typeof id !== 'string') return false
    return /^(s[0-9]+\/)?[a-z0-9-]+:[1-9][0-9]*$/.test(id)
  }
  #path() { return this.#syncPath ?? this.#context.getStore() ?? [] }
  #hasUndefined = false
  #stringify(frame) { return this.#hasUndefined ? encode(frame) : JSON.stringify(frame) }
  #write(frame) { if (this.#closed) throw this.#closed; this.#transmit(encode(frame)) }
  // The largest message this side may send: the channel's `maxMessage`, or
  // the session's `maxTransfer` when the far end takes chunks (#1361). The
  // session's cap binds either way: a smaller `maxTransfer` refuses a frame
  // the channel alone would take.
  #limit() { return this.#chunking() ? this.#maxTransfer : Math.min(this.#max, this.#maxTransfer) }
  // Whether the far end declared `chunked`, and the channel's limit leaves
  // room for a chunk frame. This side always declares it (#1361).
  #chunking() { return this.supports('chunked') && chunkSize(this.#max) > 0 }
  // Send one encoded frame: whole, or as `chunk` frames when it is over the
  // channel's message limit and the far end declared `chunked` (#1361). All
  // chunks of one transfer go out in one go, with no frame between them.
  #transmit(text) {
    if (!this.#chunking()) return this.#send(text)
    // 0: certainly within the channel's limit, counted no further.
    if (sizeOver(text, this.#max) === 0) return this.#send(text)
    const bytes = Buffer.from(text, 'utf8')
    const length = chunkSize(this.#max)
    const transfer = `${this.#local}${++this.#transfers}`
    for (let at = 0, seq = 0; at < bytes.length; seq++) {
      const last = at + length >= bytes.length
      this.#send(encode({ op: 'chunk', transfer, seq, last, data: bytes.subarray(at, at + length).toString('base64') }))
      at += length
    }
  }
  #allocate() {
    if (this.#closed) throw this.#closed
    if (!this.#handshake) throw new Error('protocol handshake incomplete')
    if (!Number.isSafeInteger(++this.#next)) throw new Error('call identifiers exhausted')
    return `${this.#local}${this.#next}`
  }
  // `depth`: the arrays and objects around `value`; an argument list
  // starts at -1, as it is not a level.
  #encode(value, grants, business, depth = 0, seen = new Set()) {
    if (value === undefined) return { type: 'undefined' }
    // A number that is not finite has no wire form (design §4.2): said here,
    // before the frame is encoded, so the call that carries it is named.
    if (typeof value === 'number') { if (!Number.isFinite(value)) throw notFinite(value); return { type: 'data', value } }
    // A container on the path already: it holds itself (D3, before the depth).
    const enter = () => { if (seen.has(value)) throw cyclic(); seen.add(value) }
    const leave = () => seen.delete(value)
    const imported = value && (typeof value === 'function' || typeof value === 'object') && this.#proxies.get(value)
    if (imported) {
      if (imported.released) throw new Error('reference released')
      return { type: 'reference', value: { id: imported.id, kind: imported.kind, home: true, origin: imported.origin } }
    }
    if (typeof value === 'function' || value instanceof Promise || isLive(value)) {
      let id = this.#identities.get(value), entry = this.#exports.get(id)
      if (!entry) {
        id = ++this.#ref
        if (!Number.isSafeInteger(id)) throw new Error('reference identifiers exhausted')
        const kind = typeof value === 'function' ? 'function' : value instanceof Promise ? 'future' : isPluginDefinition(value) ? 'plugin' : 'object'
        if (kind === 'plugin' && !this.#declared.includes('plugins')) throw new ValueError('cannot send a plugin definition: the far end does not accept plugin definitions (it did not declare the capability plugins)')
        entry = { origin: [...this.#path()], value, kind, grants: 0, business, call: kind === 'future' ? this.#promiseCalls.get(value) : undefined, owner: this.#owner() }
        this.#identities.set(value, id); this.#exports.set(id, entry)
        if (entry.kind === 'future') {
          if (business) this.#active++
          value.then(value => { entry.result = { ok: true, value } }, error => { entry.result = { ok: false, value: error } })
            .finally(() => { if (business) this.#finish() })
        }
      }
      if (!Number.isSafeInteger(entry.grants + 1)) throw new Error('reference grant overflow')
      entry.grants++; grants.push(id)
      return { type: 'reference', value: { id, kind: entry.kind, home: false, origin: entry.origin } }
    }
    const tag = tagOf(value)
    if (tag) return this.#encodeTagged(value, tag, grants, business, depth, seen)
    // Binary data is a Uint8Array, an ArrayBuffer or a DataView: another
    // typed array's element type would be lost.
    if (ArrayBuffer.isView(value)) throw new ValueError(`cannot send ${describe(value)}: binary data crosses as a Uint8Array (or Buffer), an ArrayBuffer or a DataView`)
    if (value !== null && typeof value === 'object' && depth >= MAX_DEPTH) throw tooDeep()
    // Undefined inside a value is null (#687 §七), also an empty slot of an
    // array: only a whole argument or result keeps it.
    if (Array.isArray(value)) {
      enter()
      try { return { type: 'list', value: Array.from(value, value => value === undefined ? { type: 'data', value: null } : this.#encode(value, grants, business, depth + 1, seen)) } } finally { leave() }
    }
    // An Error passed as a value (e.g. to a callback) crosses as data.
    if (value instanceof Error) return { type: 'data', value: { name: value.name, message: value.message, ...(typeof value.stack === 'string' ? { stack: value.stack } : {}) } }
    if (value !== null && typeof value === 'object' && needsRecord(value)) {
      enter()
      try { return { type: 'record', value: Object.fromEntries(Object.entries(value).map(([key, item]) => [key, item === undefined ? { type: 'data', value: null } : this.#encode(item, grants, business, depth + 1, seen)])) } } finally { leave() }
    }
    if (checkData(value, new Set(), depth)) this.#hasUndefined = true
    return { type: 'data', value }
  }
  // A Date, binary data, a Map, a Set, a bigint or an SDK constructor's
  // value, to a far end that declared it takes `tag`; else this call fails.
  #encodeTagged(value, tag, grants, business, depth, seen) {
    if (!this.#declared.includes(`value-${tag}`)) throw why(undeclared(value, tag), 'tag')
    switch (tag) {
      case 'instant': return { type: tag, value: instantText(value) }
      case 'bytes': return { type: tag, value: base64Encode(bytesOf(value)) }
      case 'bigint': return { type: tag, value: checkText(tag, String(value)) }
      case 'map': case 'set': {
        // Each a level, as an array is (#279); a map or set that holds
        // itself says so (D3).
        if (seen.has(value)) throw cyclic()
        if (depth >= MAX_DEPTH) throw tooDeep()
        seen.add(value)
        try {
          const entries = tag === 'map' ? [...value] : [...value].map(element => [element])
          checkKeys(entries.map(([key]) => keyOf(key)), tag === 'map' ? 'map key' : 'set element')
          const item = item => this.#encode(item, grants, business, depth + 1, seen)
          // Undefined in a map is null, as in data (design V10).
          return { type: tag, value: entries.map(([key, entry]) => tag === 'set' ? item(key) : [item(key), entry === undefined ? { type: 'data', value: null } : item(entry)]) }
        } finally { seen.delete(value) }
      }
      default: return { type: tag, value: checkText(tag, value.value) }
    }
  }
  #rollback(grants) {
    for (const id of grants) { const entry = this.#exports.get(id); if (--entry.grants === 0) this.#exports.delete(id) }
  }
  // What is being decoded: the first value this side does not take, and the
  // references imported (`#decodeValue`).
  #decoding
  // Decode `wire`, a call's arguments or result, as `{ value }`; or as
  // `{ refused }`, why only that call fails: a tagged value not in its
  // format, or map keys that collide. Decoding goes on past a refused
  // value, so every reference in it is imported, and then released again,
  // as for a value dropped. A frame not in the protocol's shape still ends
  // the session.
  // `args`: `wire` is a call's arguments, each a whole argument, which keeps
  // undefined.
  #decodeValue(wire, args = false) {
    const decoding = { refused: undefined, imported: [] }, outer = this.#decoding
    this.#decoding = decoding
    let value
    try { value = args && wire?.type === 'list' && Array.isArray(wire.value) ? wire.value.map(item => this.#decode(item)) : this.#decode(wire) } finally { this.#decoding = outer }
    if (!decoding.refused) return { value }
    const counts = new Map()
    for (const record of decoding.imported) counts.set(record, (counts.get(record) ?? 0) + 1)
    for (const [record, count] of counts) {
      if (record.released) continue
      if (count >= record.grants) { this.#finalizer.unregister(record); this.#release(record); continue }
      record.grants -= count
      try { this.#write({ op: 'release', reference: record.id, count }) } catch (error) { this.#fault(error) }
    }
    return { refused: decoding.refused }
  }
  #refuse(error) {
    if (!(error instanceof ValueError) || !this.#decoding) throw error
    this.#decoding.refused ??= error
    return undefined
  }
  // A tagged value's text, as `read` makes it this side's value.
  #text(wire, read) {
    if (typeof wire.value !== 'string') throw new Error(`invalid ${wire.type} value`)
    try { return read(wire.value) } catch (error) { return this.#refuse(error) }
  }
  // A map's entries or a set's elements, made into a Map or Set once all
  // are decoded and checked as keys; undefined when the call is refused.
  #collection(wire, what, make) {
    const entries = wire.type === 'map'
      ? wire.value.map(([key, value]) => [key, this.#decode(key), this.#decode(value)])
      : wire.value.map(element => [element, this.#decode(element)])
    if (this.#decoding?.refused) return undefined
    // Undefined in a map is null, as in data (design V10).
    const made = make(entries.map(([, key, value]) => wire.type === 'map' ? [key, value === undefined ? null : value] : key))
    try { checkKeys(entries.map(([key, value]) => [key?.type, value]), what, made) } catch (error) { return this.#refuse(error) }
    return made
  }
  #decode(wire) {
    switch (wire?.type) {
      case 'instant': return this.#text(wire, instantFromText)
      // Strings in JavaScript, as written (design §2).
      case 'datetime': case 'date': case 'time': case 'decimal': case 'uuid': return this.#text(wire, text => checkText(wire.type, text))
      case 'bigint': return this.#text(wire, text => BigInt(checkText('bigint', text)))
      case 'bytes': return this.#text(wire, base64Decode)
      case 'map':
        if (!Array.isArray(wire.value) || wire.value.some(entry => !Array.isArray(entry) || entry.length !== 2)) throw new Error('invalid map')
        return this.#collection(wire, 'map key', entries => new Map(entries))
      case 'set':
        if (!Array.isArray(wire.value)) throw new Error('invalid set')
        return this.#collection(wire, 'set element', elements => new Set(elements))
      case 'undefined': return undefined
      case 'data': return wire.value
      // Undefined inside a value is null, also from an older far end (§七).
      case 'list': return wire.value.map(value => this.#decode(value) ?? null)
      case 'signal': {
        // The caller may cancel this call: the method sees a real AbortSignal.
        if (!this.#decodingFor) throw new Error('a signal is only valid as a call argument')
        let controller = this.#signals.get(this.#decodingFor)
        if (!controller) this.#signals.set(this.#decodingFor, controller = new AbortController())
        return controller.signal
      }
      case 'record': {
        if (wire.value === null || typeof wire.value !== 'object' || Array.isArray(wire.value)) throw new Error('invalid record')
        return Object.fromEntries(Object.entries(wire.value).map(([key, value]) => { const item = this.#decode(value); return [key, item === undefined ? null : item] }))
      }
      case 'reference': {
        const { id, home, kind, origin } = wire.value
        if (!Number.isSafeInteger(id) || id <= 0 || !['function', 'future', 'object', 'plugin'].includes(kind) || typeof home !== 'boolean' || !Array.isArray(origin) || origin.some(id => !this.#callId(id))) throw new Error('invalid reference')
        if (home) return this.#export(id, kind).value
        // A test host (the testing tool) keeps the definition to hand it
        // back, which is how its `load` mounts it in the runtime that made
        // it. Every other session is told it cannot be used here: only the
        // call it came in fails (an older host may send one, #675), and it
        // is released.
        if (kind === 'plugin' && this.#endpoint.host !== true) {
          this.#decoding?.imported.push({ id, kind, grants: 1, released: false })
          return this.#refuse(new ValueError(PLUGIN_FROM_ELSEWHERE))
        }
        let proxy = this.#imports.get(id)?.deref()
        if (proxy) {
          const record = this.#proxies.get(proxy)
          if (record.kind !== kind || JSON.stringify(record.origin) !== JSON.stringify(origin) || !Number.isSafeInteger(record.grants + 1)) throw new Error('invalid repeated grant')
          record.grants++; this.#decoding?.imported.push(record); return proxy
        }
        const record = { id, kind, origin, grants: 1, released: false }
        const check = () => { if (record.released) throw new Error('reference released') }
        proxy = kind === 'function'
          ? remoteFunction((...args) => {
            check()
            // Asynchronous outside a synchronous call, the value itself inside
            // one: nothing could await there (#932 §3.2).
            return blocking > 0
              ? this.#requestSync('call', { reference: id }, args)
              : this.#requestAsync('call', { reference: id }, args)
          })
          : kind === 'object' ? this.#remoteObject(id, check)
            : kind === 'plugin' ? pluginHandle()
              : new RemotePromise(() => { check(); return this.#requestAsync('await', { reference: id }, undefined, origin) })
        record.weak = new WeakRef(proxy)
        this.#imports.set(id, record.weak); this.#proxies.set(proxy, record)
        this.#decoding?.imported.push(record)
        this.#finalizer.register(proxy, record, record)
        return proxy
      }
      default: throw new Error('invalid wire value')
    }
  }
  // A received object with methods (#687 §四): every name read is a method,
  // an asynchronous call of the original object's; it has no fields.
  #remoteObject(id, check) {
    const methods = new Map()
    // Each method keeps the proxy alive: a method taken off it (`const {
    // get } = cache`) keeps the object, as a function reference would.
    let proxy
    const method = name => {
      let call = methods.get(name)
      if (!call) {
        call = (...args) => { try { if (!proxy) throw new Error('reference released'); check() } catch (error) { return Promise.reject(error) } return this.#requestAsync('call', { reference: id, method: name }, args) }
        methods.set(name, call)
      }
      return call
    }
    const show = () => REMOTE
    // `util.inspect` (and so `console.log`) reads a proxy's target itself.
    const target = Object.create(null)
    Object.defineProperty(target, INSPECT, { value: show })
    proxy = new Proxy(target, {
      get: (_target, name) => {
        if (name === INSPECT || name === 'toString' || name === Symbol.toPrimitive) return show
        if (typeof name === 'symbol' || NOT_METHODS.has(name)) return undefined
        return method(name)
      },
      has: (_target, name) => name === INSPECT || (typeof name === 'string' && !NOT_METHODS.has(name)),
      set: () => false,
      defineProperty: () => false,
      deleteProperty: () => false,
    })
    REMOTE_OBJECTS.add(proxy)
    return proxy
  }
  #export(id, kind) {
    const entry = this.#exports.get(id)
    if (!entry || (kind && entry.kind !== kind)) throw new Error('unknown, released or mismatched reference')
    return entry
  }
  #release(record) {
    if (record.released) return
    record.released = true
    if (this.#imports.get(record.id) === record.weak) this.#imports.delete(record.id)
    if (!this.#closed) { try { this.#write({ op: 'release', reference: record.id, count: record.grants }) } catch (error) { this.#fault(error) } }
  }
  // Reference table sizes: exported (granted, not yet released by the far
  // end) and imported (not yet released). Diagnostics for tests (risk P4).
  references() { return { exports: this.#exports.size, imports: this.#imports.size } }
  // Explicit release is an adapter/test operation. Session close does not wait
  // for JS GC; ordinary native functions are retained through their proxies.
  release(proxy) {
    const record = this.#proxies.get(proxy)
    if (!record) throw new Error('not an imported reference')
    this.#finalizer.unregister(record); this.#release(record)
  }
  #request(op, fields, args, finish, origin = [], sync = false, site = callSite(), described, awaited = true, settled = false) {
    // `site`: where the plugin's code made the call, the stack an error it
    // gets back has and what it adds when thrown on (§4.4).
    const id = this.#allocate(), grants = []
    this.#hasUndefined = false
    try {
      const call = () => describeCall(op, fields, described?.call)
      const frame = { op, id, path: [...new Set([...this.#path(), ...origin])], ...fields, ...(op === 'await' ? {} : { args: this.#encodeArgs(args, grants, call, described?.payload) }) }
      // This thread waits for the reply: the host checks for wait cycles
      // (#228).
      if (sync) frame.sync = true
      // The caller will not wait for this result: no wait edge (SESS-83).
      // Absent means it will, the conservative reading.
      if (!awaited) frame.awaited = false
      if (settled && (op === 'invoke' || op === 'call') && this.supports('settled-invoke')) frame.settled = true
      const encoded = this.#stringify(frame)
      // Over the limit, only this call fails, before it is sent (#675). The
      // limit is the channel's, or the reassembly cap when the far end
      // declared `chunked` (#1361).
      const limit = this.#limit()
      const size = sizeOver(encoded, limit)
      if (size > limit) {
        const items = frame.args?.type === 'list' ? frame.args.value : []
        const sizes = items.map(item => Buffer.byteLength(encode(item)))
        const largest = sizes.indexOf(Math.max(...sizes))
        const what = largest < 0 ? 'the arguments' : `argument ${largest + 1}`
        throw badValue(new RangeError(`${cannotSend(call(), what)}: ${overLimit(size, limit)}`), largest < 0 ? { part: 'arguments', limit, reason: 'limit' } : { part: 'argument', argument: largest + 1, limit, reason: 'limit' })
      }
      this.#pending.set(id, finish); this.#sites.set(id, site); this.#transmit(encoded)
    } catch (error) { this.#pending.delete(id); this.#sites.delete(id); this.#rollback(grants); throw error }
    return id
  }
  // A call's arguments, each nested at most MAX_DEPTH deep: what cannot be
  // sent says which argument of `call` it is.
  // `payload`: the name of the event whose arguments these are (D7): its
  // arguments as a whole cannot be sent, so the error says the event's name
  // and `part` is `payload`.
  #encodeArgs(args, grants, call, payload) {
    const refuse = index => error => payload ? ofPayload(error, payload) : ofArgument(error, index, call())
    if (!Array.isArray(args)) return this.#encode(args, grants, true, -1)
    return { type: 'list', value: Array.from(args, (arg, index) => {
      try { return this.#encode(arg, grants, true, 0) } catch (error) { throw refuse(index)(error) }
    }) }
  }
  #requestSync(op, fields, args, described) {
    let result, answered = false
    const id = this.#request(op, fields, args, value => {
      result = value
      if (!answered) { answered = true; this.#unanswered-- }
    }, [], true, callSite(), described)
    this.#waiting.push(id)
    this.#unanswered++
    blocking++
    try {
      for (const job of this.#queued) this.#run(job)
      while (!result) this.#pump(() => !!result)
    }
    finally {
      blocking--
      this.#waiting.pop()
      // A reply read during the drain answers its call at once: the frame
      // behind it on the same drain is read on a thread about to be free.
      if (!answered) { answered = true; this.#unanswered-- }
      if (!this.#waiting.length) for (const job of this.#queued) queueMicrotask(() => this.#run(job))
    }
    if (!result.ok) throw result.value
    return result.value
  }
  #requestAsync(op, fields, args, origin, described, settled = false) {
    // Taken here, before the Promise's executor adds its frame.
    const site = callSite()
    return new Promise((resolve, reject) => {
      const done = this.#outgoing?.()
      const finish = result => { done?.(); if (result.ok) resolve(result.value); else reject(result.value) }
      try { this.#request(op, fields, args, finish, origin, false, site, described, true, settled) } catch (error) { done?.(); throw error }
    })
  }
  invoke(target, method, args, described) { return this.#requestSync('invoke', { target, method }, args, described) }
  // Promise assimilation here is intentional: this is the generated async
  // method API. Synchronous invoke returns the Promise reference itself.
  invokeAsync(target, method, args, described) { return this.#requestAsync('invoke', { target, method }, args, undefined, described, true) }
  // Send a call nobody waits for; `answered({ ok, value })` is told its
  // reply as the reply's frame is taken, before the next frame (or the
  // session's end), not on a later tick (events protocol §5.5).
  // Send a call nobody waits for; `answered({ ok, value })` is told its
  // reply as the reply's frame is taken, before the next frame (or the
  // session's end), not on a later tick (events protocol §5.5). Its frame
  // says the result is not awaited (SESS-83).
  invokeAnswered(target, method, args, answered, described) { this.#request('invoke', { target, method }, args, answered, [], false, callSite(), described, false) }
  // Call an imported function asynchronously (a waterfall's `next`, #464);
  // calling the function itself is asynchronous outside a synchronous call
  // and returns the value inside one (#932 §3.2).
  callFunctionAsync(proxy, args) {
    const record = this.#proxies.get(proxy)
    if (!record || record.kind !== 'function') return Promise.reject(new TypeError('not an imported function'))
    if (record.released) return Promise.reject(new Error('reference released'))
    return this.#requestAsync('call', { reference: record.id }, args)
  }
  // Run `run` as a synchronous call of this thread (#932): a received
  // function it calls answers now, not as a Promise. A filter's answer is a
  // decision taken during the dispatch, so the runtime asks it this way.
  withinSync(run) {
    blocking++
    try { return run() } finally { blocking-- }
  }
  // Call an imported function synchronously: a Cordis waterfall's `next` in a
  // synchronous chain (#918), where the listener's value is needed at once.
  callFunctionSync(proxy, args) {
    const record = this.#proxies.get(proxy)
    if (!record || record.kind !== 'function') throw new TypeError('not an imported function')
    if (record.released) throw new Error('reference released')
    return this.#requestSync('call', { reference: record.id }, args)
  }
  drain() { return this.#active ? new Promise(resolve => this.#draining.push(resolve)) : Promise.resolve() }
  #finish() { if (--this.#active === 0) for (const resolve of this.#draining.splice(0)) resolve() }
  // One `chunk` of a frame over the channel's limit (#1361). A transfer is
  // taken in order, one at a time; nothing reaches the session until its last
  // chunk, and a broken transfer ends the session (there is no call to fail).
  #receiveChunk(frame) {
    if (!this.#handshake) throw new Error('request before protocol handshake')
    if (!this.supports('chunked')) throw new Error('chunk frame from a far end that did not declare chunked')
    if (typeof frame.transfer !== 'string' || frame.transfer === '') throw new Error('chunk frame without a transfer id')
    if (!Number.isSafeInteger(frame.seq) || frame.seq < 0) throw new Error('invalid chunk frame: invalid seq')
    if (typeof frame.last !== 'boolean') throw new Error('invalid chunk frame: invalid last')
    if (typeof frame.data !== 'string') throw new Error('invalid chunk frame: invalid data')
    for (const key of Object.keys(frame)) {
      if (!['op', 'transfer', 'seq', 'last', 'data'].includes(key)) throw new Error(`invalid chunk frame: unknown field "${key}"`)
    }
    const id = frame.transfer
    if (this.#transfer && this.#transfer.id !== id) throw new Error(`chunked transfer ${this.#transfer.id}: transfer ${id} started before it ended`)
    const expected = this.#transfer?.next ?? 0
    if (frame.seq !== expected) throw new Error(`chunked transfer ${id}: expected chunk ${expected}, got ${frame.seq}`)
    let part
    try { part = base64Decode(frame.data) } catch (error) { throw new Error(`chunked transfer ${id}: ${error.message}`) }
    if (!this.#transfer) this.#transfer = { id, next: 0, parts: [], bytes: 0 }
    this.#transfer.bytes += part.length
    if (this.#transfer.bytes > this.#maxTransfer) {
      const mib = this.#maxTransfer % MIB === 0 ? ` (${this.#maxTransfer / MIB} MiB)` : ''
      throw new Error(`chunked transfer ${id}: over the limit of ${this.#maxTransfer} bytes${mib}`)
    }
    this.#transfer.parts.push(Buffer.from(part.buffer, part.byteOffset, part.byteLength))
    this.#transfer.next += 1
    if (!frame.last) return
    const parts = this.#transfer.parts
    this.#transfer = undefined
    let text
    try { text = UTF8.decode(Buffer.concat(parts)) } catch { throw new Error('received a message that is not valid UTF-8') }
    const complete = decode(text)
    // A chunk wraps one frame's bytes: it may not wrap another chunk.
    if (complete?.op === 'chunk') throw new Error('chunk frame inside a chunked transfer')
    this.receive(complete)
  }
  receive(frame) {
    if (this.#closed) return
    try {
      // A chunked frame is the frame its chunks join (#1361): buffered here,
      // dispatched only once the last chunk completes it.
      if (frame.op === 'chunk') { this.#receiveChunk(frame); return }
      if (frame.op === 'hello') {
        if (this.#handshake) throw new Error('duplicate protocol handshake')
        this.#greet(frame)
        this.#handshake = true; this.#resolveReady(); return
      }
      if (!this.#handshake) throw new Error('request before protocol handshake')
      // #635: unknown fields do not end the session. A reply's fails only
      // the call waiting for it; `release`/`cancel` ignore theirs.
      const ignored = unknownFrameFields(frame, this.supports('settled-invoke'))
      if (ignored.length && (frame.op === 'return' || frame.op === 'throw')) {
        if (frame.op === 'throw' && (typeof frame.error?.name !== 'string' || typeof frame.error.message !== 'string')) throw new Error('invalid error')
        const pending = this.#pending.get(frame.id)
        if (!pending) throw new Error('response for unknown call')
        this.#pending.delete(frame.id); this.#sites.delete(frame.id); pending({ ok: false, value: badFrame(frame.op, ignored) }); return
      }
      if (frame.op === 'return' || frame.op === 'throw') {
        // Decode/pin before admitting a subsequent release frame.
        if (frame.op === 'throw' && (typeof frame.error?.name !== 'string' || typeof frame.error.message !== 'string')) throw new Error('invalid error')
        // A result this side does not take fails the call waiting for it.
        const { value, refused } = frame.op === 'return' ? this.#decodeValue(frame.value) : { value: decodeError(frame.error, this.#sites.get(frame.id)), refused: undefined }
        const pending = this.#pending.get(frame.id)
        if (!pending) throw new Error('response for unknown call')
        this.#pending.delete(frame.id); this.#sites.delete(frame.id); pending(refused ? { ok: false, value: refused } : { ok: frame.op === 'return', value }); return
      }
      if (frame.op === 'cancel') {
        if (typeof frame.id !== 'string') throw new Error('invalid cancel')
        const id = frame.id
        let known = false
        // A call still queued never runs: drop it and acknowledge. A call
        // already running keeps running, but its result is dropped and the
        // cancel acknowledged; an await stops waiting the same way. The
        // caller receives exactly one resolution: this ack or the reply
        // written before the cancel was read (protocol 5, #1099).
        const queued = [...this.#queued].find(job => job.frame.id === id)
        if (queued) {
          this.#queued.delete(queued)
          this.#admitted.delete(id)
          this.#signals.delete(id)
          if (queued.business) this.#finish()
          known = true
        } else if (this.#admitted.has(id)) {
          this.#suppressed.add(id)
          known = true
        }
        const awaited = this.#awaits.get(id)
        if (awaited !== undefined) {
          this.#awaits.delete(id)
          this.#suppressed.add(id)
          known = true
        }
        const call = this.#signals.has(id) ? id : awaited
        this.#signals.get(call)?.abort(new DOMException('The operation was cancelled by the caller', 'AbortError'))
        if (known) this.#write({ op: 'ack', id })
        return
      }
      if (frame.op === 'ack') {
        if (typeof frame.id !== 'string') throw new Error('invalid ack')
        // This side never gives a call up (a JS Promise is not cancelled),
        // so there is no cancelled table to clear; an ack is read and
        // ignored, like one that crossed its reply.
        return
      }
      if (frame.op === 'release') {
        const entry = this.#export(frame.reference)
        if (!Number.isSafeInteger(frame.count) || frame.count <= 0 || frame.count > entry.grants) throw new Error('invalid reference release count')
        if ((entry.grants -= frame.count) === 0) this.#exports.delete(frame.reference)
        return
      }
      if (!['invoke', 'call', 'get', 'await'].includes(frame.op) || typeof frame.id !== 'string' || !frame.id.startsWith(this.#remote) || !Array.isArray(frame.path) || frame.path.some(id => typeof id !== 'string') || frame.path.includes(frame.id)) throw new Error('invalid invocation')
      if (frame.awaited !== undefined && typeof frame.awaited !== 'boolean') throw new Error('invalid awaited')
      if (frame.settled !== undefined && typeof frame.settled !== 'boolean') throw new Error('invalid settled')
      const digits = frame.id.slice(this.#remote.length), sequence = Number(digits)
      if (!/^[1-9][0-9]*$/.test(digits) || !Number.isSafeInteger(sequence) || sequence <= this.#received) throw new Error('invalid or repeated invocation identity')
      this.#received = sequence
      if (frame.op === 'invoke' && (typeof frame.target !== 'string' || typeof frame.method !== 'string')) throw new Error('invalid target or method')
      if (frame.op === 'call' && frame.method !== undefined && typeof frame.method !== 'string') throw new Error('invalid method')
      if (frame.op === 'get' && typeof frame.property !== 'string') throw new Error('invalid property')
      // The call frame carries a field this side does not know: only this
      // call fails, with `bad-frame` (#635).
      if (ignored.length) {
        this.#signals.delete(frame.id)
        this.#write({ op: 'throw', id: frame.id, error: encodeError(badFrame(frame.op, ignored)) })
        return
      }
      let decoded
      this.#decodingFor = frame.id
      try { decoded = frame.op === 'await' || frame.op === 'get' ? { value: undefined } : this.#decodeValue(frame.args, true) } finally { this.#decodingFor = undefined }
      const kind = frame.op === 'await' ? 'future' : frame.op === 'get' || frame.method !== undefined ? 'object' : 'function'
      const entry = frame.op === 'invoke' ? undefined : this.#export(frame.reference, kind)
      // Arguments this side does not take: only this call fails.
      if (decoded.refused) {
        this.#signals.delete(frame.id)
        this.#write({ op: 'throw', id: frame.id, error: encodeError(decoded.refused) })
        return
      }
      const args = decoded.value
      const business = entry?.business ?? frame.target !== ''
      if (business) this.#active++
      const key = frame.op === 'invoke' && frame.target === '' ? this.#holds?.(frame.method, args) : undefined
      const job = { frame, args, entry, business, key }
      this.#admitted.add(frame.id)
      this.#queued.add(job)
      if (frame.op === 'invoke' && frame.target === '' && this.#inline.has(frame.method)) {
        this.#queued.delete(job)
        this.#execute(frame, args, entry, business)
        return
      }
      if (this.#waiting.length) this.#run(job)
      else queueMicrotask(() => this.#run(job))
    } catch (error) { this.#fault(error) }
  }
  #run(job) {
    if (!this.#queued.has(job)) return
    // A later call of a name whose earlier emit has not run yet waits behind
    // it too, even when its path is on the waiting chain: starting it now
    // would let it overtake the earlier emit (§5.5).
    if (job.key !== undefined) {
      for (const other of this.#queued) {
        if (other === job) break
        if (other.key === job.key) return
      }
    }
    if (this.#waiting.length && !this.#waiting.some(id => job.frame.path.includes(id)) && !(this.#answersWaiting && job.frame.sync === true)) return
    this.#queued.delete(job)
    this.#execute(job.frame, job.args, job.entry, job.business)
  }
  #execute(frame, args, entry, business) {
    if (this.#closed) { if (business) this.#finish(); return }
    const path = [...frame.path, frame.id]
    const previous = this.#syncPath
    // The far end waits for this call (a `sync` method, a synchronous
    // waterfall): anything it calls here is synchronous too (#932 §3.2).
    const synchronous = frame.sync === true
    if (synchronous) blocking++
    this.#syncPath = path
    // The call answered, for messages: an await's is the call that
    // returned the Promise, when it was one of the far end's.
    const call = frame.op === 'await' ? this.#resultOf.get(entry.value) : describeCall(frame.op, frame)
    try {
      this.#context.run(path, () => {
        if (frame.op === 'await') {
          if (entry.call) this.#awaits.set(frame.id, entry.call)
          if (entry.result) this.#respond(frame.id, entry.result, business, call)
          // The developer's call, never the ids the chain is made of (#1067,
          // diagnostics §4.3): the promise settles only when the loop runs,
          // which a synchronous call this side still waits for holds. A call
          // whose reply was read on the pump's drain holds nothing (#639): the
          // wait ends when the drain ends.
          else if (this.#unanswered) this.#respond(frame.id, { ok: false, value: Object.assign(new Error(`${call ?? 'awaiting a result'} would wait on itself: it is awaited inside the synchronous call that produces it (synchronous calls)`), { name: 'SyncWaitCycle' }) }, business)
          else entry.value.then(value => this.#respond(frame.id, { ok: true, value }, business, call), value => this.#respond(frame.id, { ok: false, value }, business, call))
          return
        }
        try {
          let value
          try {
            value = frame.op === 'get' ? entry.value[frame.property]
              : frame.op === 'call' && frame.method !== undefined ? this.#within(entry.owner, () => {
                const method = entry.value[frame.method]
                // Object's own (`hasOwnProperty`, ...) are not the object's methods.
                if (typeof method !== 'function' || method === Object.prototype[frame.method]) throw noMethod(entry.value, frame.method, method)
                return Reflect.apply(method, entry.value, args)
              })
                : frame.op === 'call' ? this.#within(entry.owner, () => Reflect.apply(entry.value, undefined, args))
                  : this.#dispatch(frame.target, frame.method, args)
          } finally {
            if (frame.op !== 'invoke' && !(value instanceof Promise)) this.#settled?.()
          }
          if (frame.op !== 'invoke' && value instanceof Promise) value.then(() => this.#settled?.(), () => this.#settled?.())
          if (value instanceof Promise) this.#resultOf.set(value, call)
          // A returned Promise keeps the call's signal until it settles.
          if (value instanceof Promise && this.#signals.has(frame.id)) {
            const call = frame.id
            this.#promiseCalls.set(value, call)
            value.then(() => this.#signals.delete(call), () => this.#signals.delete(call))
          }
          if (frame.settled === true && value instanceof Promise) {
            value.then(
              settled => this.#respond(frame.id, { ok: true, value: settled }, business, call),
              error => this.#respond(frame.id, { ok: false, value: error }, business, call),
            )
            return
          }
          this.#respond(frame.id, { ok: true, value }, business, call)
        } catch (value) { this.#respond(frame.id, { ok: false, value }, business, call) }
      })
    } finally {
      this.#syncPath = previous
      if (synchronous) blocking--
    }
  }
  // Answer the far end's call `id` (of `call`, for messages): a result that
  // cannot be sent (a value the far end does not take, a message over the
  // limit) is answered with an error saying why instead (#675).
  #respond(id, result, business, call) {
    this.#admitted.delete(id)
    const suppressed = this.#suppressed.delete(id)
    this.#awaits.delete(id)
    if (!(result.ok && result.value instanceof Promise && this.#promiseCalls.has(result.value))) this.#signals.delete(id)
    if (suppressed) {
      // The cancel was acknowledged already: the result is dropped (with
      // what it held) and no reply follows (#1099).
      if (business) this.#finish()
      return
    }
    const grants = []
    try {
      if (this.#closed) return
      let frame
      this.#hasUndefined = false
      try {
        frame = result.ok ? { op: 'return', id, value: this.#encode(result.value, grants, business) } : { op: 'throw', id, error: encodeError(result.value) }
        frame = result.ok ? this.#stringify(frame) : encode(frame)
      } catch (error) {
        this.#rollback(grants); grants.length = 0
        frame = encode({ op: 'throw', id, error: encodeError(result.ok ? ofResult(error, call) : error) })
      }
      const limit = this.#limit()
      const size = sizeOver(frame, limit)
      if (size > limit) {
        this.#rollback(grants); grants.length = 0
        const what = result.ok ? 'the result' : result.value instanceof Error ? `the error ${result.value.name}` : 'the error'
        frame = encode({ op: 'throw', id, error: encodeError(badValue(new RangeError(`${cannotSend(call, what)}: ${overLimit(size, limit)}`), { part: result.ok ? 'result' : 'error', limit, reason: 'limit' })) })
      }
      this.#transmit(frame)
    } catch (error) { this.#fault(error) }
    finally { if (business) this.#finish() }
  }
}
