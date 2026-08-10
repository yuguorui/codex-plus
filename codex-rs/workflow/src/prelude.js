const __wfObject = Object;
const __wfObjectFreeze = Object.freeze;
const __wfObjectDefineProperty = Object.defineProperty;
const __wfObjectDefineProperties = Object.defineProperties;
const __wfObjectGetOwnPropertyNames = Object.getOwnPropertyNames;
const __wfObjectGetPrototypeOf = Object.getPrototypeOf;
const __wfObjectHasOwn = Object.prototype.hasOwnProperty;
const __wfObjectKeys = Object.keys;
const __wfObjectValues = Object.values;
const __wfObjectEntries = Object.entries;
const __wfObjectIs = Object.is;
const __wfArrayIsArray = Array.isArray;
const __wfPromiseResolve = Promise.resolve.bind(Promise);
const __wfPromiseAllSettled = Promise.allSettled.bind(Promise);
const __wfJsonParse = JSON.parse;
const __wfJsonStringify = JSON.stringify;
const __wfWeakSet = WeakSet;
const __wfWeakMap = WeakMap;
const __wfSet = Set;
const __wfMap = Map;
const __wfError = Error;
const __wfTypeError = TypeError;
const __wfRangeError = RangeError;
const __wfString = String;
const __wfNumber = Number;
const __wfNumberIsFinite = Number.isFinite;
const __wfMathMax = Math.max;
const __wfMathTrunc = Math.trunc;
const __wfReflectConstruct = Reflect.construct;
const __wfInfinity = Infinity;

const __wfMaxItems = 4096;
const __wfMaxTimers = 64;
const __wfMaxProgressTextBytes = 256;
const __wfMaxParallelErrorBytes = 512;
const __wfInputRecursionGuard = 256;
const __wfResultSanitizeLimits = __wfObjectFreeze({
  maxDepth: 64,
  errorName: "WorkflowResultLimitError",
  label: "workflow result",
});
const __wfSchemaSanitizeLimits = __wfObjectFreeze({
  maxDepth: 64,
  maxNodes: 4 * 1024,
  errorName: "WorkflowSchemaLimitError",
  label: "workflow agent schema",
});
const __wfValueSanitizeLimits = __wfObjectFreeze({
  maxDepth: 64,
  errorName: "WorkflowValueLimitError",
  label: "workflow value",
});
let __wfNextAgentIndex = 0;
let __wfNextInvocationGroup = 0;
let __wfNextChildInvocation = 0;
let __wfRunTokens = 0;
let __wfPhaseIndex = __wfInitialPhaseIndex ?? undefined;
let __wfPhaseTitle = __wfInitialPhaseTitle ?? undefined;
let __wfChildPhaseSet = false;
const __wfHostNotify = globalThis.notify;
const __wfHostAgent = globalThis.tools.workflow_agent;
const __wfHostChild = globalThis.tools.workflow_child;
const __wfHostDeclaredInput = globalThis.tools.workflow_declared_input;
const __wfHostInputArtifact = globalThis.tools.workflow_input_artifact;
const __wfHostResult = globalThis.tools[__wfResultToolName];
const __wfHostSetTimeout = globalThis.setTimeout;
const __wfHostClearTimeout = globalThis.clearTimeout;
const __wfHostContinuationScope = globalThis.__codexContinuationScope;
const __wfHostSetContinuationScope = globalThis.__codexSetContinuationScope;
const __wfActiveTimers = new __wfSet();
const __wfObjectArtifacts = new __wfWeakMap();

delete globalThis.__codexContinuationScope;
delete globalThis.__codexSetContinuationScope;

function __wfSetTimeout(callback, delay = 0) {
  if (typeof callback !== "function") throw new __wfTypeError("setTimeout expects a function callback");
  // Coerce delay before checking the active-timer cap so valueOf() cannot re-enter
  // and bypass __wfMaxTimers or schedule a timer after throwing.
  const numericDelay = delay === undefined ? 0 : __wfNumber(delay);
  if (__wfActiveTimers.size >= __wfMaxTimers) {
    throw new __wfRangeError("clear or await existing workflow timers before creating more");
  }
  let timeoutId;
  timeoutId = __wfHostSetTimeout(() => {
    __wfActiveTimers.delete(timeoutId);
    callback();
  }, numericDelay);
  __wfActiveTimers.add(timeoutId);
  return timeoutId;
}

function __wfClearTimeout(timeoutId) {
  if (timeoutId === undefined || timeoutId === null) {
    __wfHostClearTimeout(timeoutId);
    return;
  }
  const numericId = __wfNumber(timeoutId);
  if (!__wfNumberIsFinite(numericId) || numericId <= 0) {
    __wfHostClearTimeout(numericId);
    return;
  }
  const normalizedId = __wfMathTrunc(numericId);
  __wfHostClearTimeout(normalizedId);
  __wfActiveTimers.delete(normalizedId);
}

__wfObjectDefineProperties(globalThis, {
  setTimeout: { value: __wfObjectFreeze(__wfSetTimeout), writable: false, configurable: false },
  clearTimeout: { value: __wfObjectFreeze(__wfClearTimeout), writable: false, configurable: false },
});

for (const __wfName of __wfUnavailableGlobalNames) {
  try { delete globalThis[__wfName]; } catch (_) { globalThis[__wfName] = undefined; }
}

const __wfPhaseTitles = __wfJsonParse(__wfPhaseTitlesJson);
const __wfPhaseIndices = new __wfMap(__wfPhaseTitles.map((title, index) => [title, index]));
let __wfNextPhaseIndex = __wfPhaseTitles.length;

function __wfErrorText(error) {
  if (error instanceof __wfError) return error.message;
  return __wfString(error);
}

function __wfNotify(value) {
  __wfHostNotify(__wfJsonStringify(value));
}

function __wfAllocateInvocationGroup(kind) {
  const scope = __wfHostContinuationScope();
  if (scope !== undefined) {
    const index = scope.nextGroup++;
    return `${scope.path}/${kind}:${index}`;
  }
  return `${kind}:${__wfNextInvocationGroup++}`;
}

function __wfReserveAgentScope(path) {
  return {
    path,
    index: __wfNextAgentIndex++,
    nextAgent: 0,
    nextChild: 0,
    nextGroup: 0,
  };
}

function __wfWithInvocationScope(scope, callback) {
  const previous = __wfHostContinuationScope();
  __wfHostSetContinuationScope(scope);
  try {
    return callback();
  } finally {
    __wfHostSetContinuationScope(previous);
  }
}

function __wfAgentInvocation() {
  const scope = __wfHostContinuationScope();
  if (scope === undefined) {
    const index = __wfNextAgentIndex++;
    return { index, invocationId: `agent:${index}` };
  }
  const ordinal = scope.nextAgent++;
  const index = ordinal === 0 ? scope.index : __wfNextAgentIndex++;
  return { index, invocationId: `${scope.path}/agent:${ordinal}` };
}

function __wfChildInvocation() {
  const scope = __wfHostContinuationScope();
  if (scope === undefined) return `workflow:${__wfNextChildInvocation++}`;
  return `${scope.path}/workflow:${scope.nextChild++}`;
}

function __wfPhaseModel(phaseIndex) {
  if (phaseIndex === undefined || phaseIndex === null) return undefined;
  const model = __wfPhaseModels[phaseIndex];
  return typeof model === "string" && model.length > 0 ? model : undefined;
}

function __wfResolvePhase(title, declareIfNew = false) {
  if (title === undefined) return undefined;
  let index = __wfPhaseIndices.get(title);
  if (index !== undefined) return index;
  index = __wfNextPhaseIndex++;
  __wfPhaseIndices.set(title, index);
  if (declareIfNew && !__wfChildMode) {
    __wfNotify({ type: "workflow_phase", index, title, kind: "declared" });
  }
  return index;
}

function __wfThrowSanitizeLimit(limits, kind) {
  if (limits === __wfResultSanitizeLimits && kind === "depth") {
    throw "WorkflowResultLimitError: return a shallower workflow result";
  }
  throw `${limits.errorName}: use a focused ${limits.label}; split larger material across additional calls or artifacts`;
}

function __wfChargeSanitizeSize(state, limits, kind, amount) {
  const maximum = kind === "bytes" ? limits.maxBytes : limits.maxNodes;
  if (maximum === undefined) return;
  if (amount > maximum - state[kind]) {
    __wfThrowSanitizeLimit(limits, kind);
  }
  state[kind] += amount;
}

function __wfChargeJsonString(state, limits, value) {
  if (limits.maxBytes === undefined) return;
  __wfChargeSanitizeSize(state, limits, "bytes", 2);
  for (let index = 0; index < value.length; index++) {
    const codeUnit = value.charCodeAt(index);
    let bytes;
    if (codeUnit === 0x22 || codeUnit === 0x5c || codeUnit === 0x08 ||
        codeUnit === 0x09 || codeUnit === 0x0a || codeUnit === 0x0c || codeUnit === 0x0d) {
      bytes = 2;
    } else if (codeUnit <= 0x1f) {
      bytes = 6;
    } else if (codeUnit <= 0x7f) {
      bytes = 1;
    } else if (codeUnit <= 0x7ff) {
      bytes = 2;
    } else if (codeUnit >= 0xd800 && codeUnit <= 0xdbff) {
      const next = value.charCodeAt(index + 1);
      if (next >= 0xdc00 && next <= 0xdfff) {
        bytes = 4;
        index += 1;
      } else {
        bytes = 6;
      }
    } else if (codeUnit >= 0xdc00 && codeUnit <= 0xdfff) {
      bytes = 6;
    } else {
      bytes = 3;
    }
    __wfChargeSanitizeSize(state, limits, "bytes", bytes);
  }
}

function __wfSanitizeValue(value, depth, state, limits) {
  if (depth > limits.maxDepth) __wfThrowSanitizeLimit(limits, "depth");
  if (value === undefined) value = null;
  if (value === null) {
    __wfChargeSanitizeSize(state, limits, "nodes", 1);
    __wfChargeSanitizeSize(state, limits, "bytes", 4);
    return { value, height: 1 };
  }
  if (typeof value === "string") {
    __wfChargeSanitizeSize(state, limits, "nodes", 1);
    __wfChargeJsonString(state, limits, value);
    return { value, height: 1 };
  }
  if (typeof value === "boolean") {
    __wfChargeSanitizeSize(state, limits, "nodes", 1);
    __wfChargeSanitizeSize(state, limits, "bytes", value ? 4 : 5);
    return { value, height: 1 };
  }
  if (typeof value === "number") {
    if (!__wfNumberIsFinite(value)) throw new __wfTypeError("workflow values must contain finite numbers");
    __wfChargeSanitizeSize(state, limits, "nodes", 1);
    __wfChargeSanitizeSize(state, limits, "bytes", __wfString(value).length);
    return { value, height: 1 };
  }
  if (typeof value !== "object") throw new __wfTypeError("workflow values must be JSON-compatible");
  if (state.active.has(value)) throw new __wfTypeError("workflow values must be acyclic JSON-compatible values");
  const cached = state.completed.get(value);
  if (cached !== undefined) {
    if (depth + cached.height - 1 > limits.maxDepth) {
      __wfThrowSanitizeLimit(limits, "depth");
    }
    __wfChargeSanitizeSize(state, limits, "nodes", cached.nodes);
    __wfChargeSanitizeSize(state, limits, "bytes", cached.bytes);
    return { value: cached.value, height: cached.height };
  }

  const initialNodes = state.nodes;
  const initialBytes = state.bytes;
  __wfChargeSanitizeSize(state, limits, "nodes", 1);
  state.active.add(value);
  let result;
  let height = 1;
  if (__wfArrayIsArray(value)) {
    if (limits === __wfSchemaSanitizeLimits && value.length > __wfMaxItems) {
      throw new __wfRangeError("pass a focused workflow array; split larger material across additional calls or artifacts");
    }
    __wfChargeSanitizeSize(
      state,
      limits,
      "bytes",
      2 + __wfMathMax(0, value.length - 1),
    );
    result = [];
    for (let index = 0; index < value.length; index++) {
      const child = __wfSanitizeValue(value[index], depth + 1, state, limits);
      result.push(child.value);
      height = __wfMathMax(height, child.height + 1);
    }
  } else {
    result = {};
    __wfChargeSanitizeSize(state, limits, "bytes", 2);
    let entryCount = 0;
    for (const key in value) {
      if (!__wfObjectHasOwn.call(value, key)) continue;
      entryCount += 1;
      if (limits === __wfSchemaSanitizeLimits && entryCount > __wfMaxItems) {
        throw new __wfRangeError("pass a focused workflow object; split larger material across additional calls or artifacts");
      }
      if (entryCount > 1) __wfChargeSanitizeSize(state, limits, "bytes", 1);
      __wfChargeJsonString(state, limits, key);
      __wfChargeSanitizeSize(state, limits, "bytes", 1);
      const child = __wfSanitizeValue(value[key], depth + 1, state, limits);
      __wfObjectDefineProperty(result, key, {
        value: child.value,
        enumerable: true,
        writable: true,
        configurable: true,
      });
      height = __wfMathMax(height, child.height + 1);
    }
  }
  state.active.delete(value);
  state.completed.set(value, {
    value: result,
    height,
    nodes: state.nodes - initialNodes,
    bytes: state.bytes - initialBytes,
  });
  return { value: result, height };
}

function __wfSanitize(value, limits = __wfResultSanitizeLimits) {
  return __wfSanitizeValue(value, 1, {
    bytes: 0,
    nodes: 0,
    active: new __wfWeakSet(),
    completed: new __wfWeakMap(),
  }, limits).value;
}

function __wfDeepFreeze(value, seen = new __wfWeakSet()) {
  if (value === null || typeof value !== "object" || seen.has(value)) return value;
  seen.add(value);
  for (const child of __wfObjectValues(value)) __wfDeepFreeze(child, seen);
  return __wfObjectFreeze(value);
}

function __wfNamedError(name, message) {
  const error = new __wfError(message);
  __wfObjectDefineProperty(error, "name", { value: name });
  return error;
}

const __wfRunErrorPrefix = "WorkflowRunError: ";
const __wfAgentErrorPrefix = "WorkflowAgentError: ";
let __wfRunLevelFailure = null;

function __wfRunLevelError(message) {
  const text = __wfString(message);
  const error = __wfNamedError(
    "WorkflowRunError",
    text.startsWith(__wfRunErrorPrefix)
      ? text.slice(__wfRunErrorPrefix.length)
      : text,
  );
  if (__wfRunLevelFailure === null) __wfRunLevelFailure = error;
  return error;
}

function __wfIsRunLevelError(error) {
  return error !== null && typeof error === "object" && error.name === "WorkflowRunError";
}

function __wfHostError(error) {
  if (__wfIsRunLevelError(error)) {
    if (__wfRunLevelFailure === null) __wfRunLevelFailure = error;
    return error;
  }
  const message = __wfErrorText(error);
  if (message.startsWith(__wfAgentErrorPrefix)) {
    return __wfNamedError("WorkflowAgentError", message.slice(__wfAgentErrorPrefix.length));
  }
  if (message.startsWith(__wfRunErrorPrefix)) return __wfRunLevelError(message);
  // Journal, artifact, persistence, and limiter failures are run-level too;
  // they cannot safely be converted into a missing agent result.
  return __wfRunLevelError(message);
}

function __wfBuildBudget() {
  return __wfObjectFreeze({
    total: __wfBudgetTotal,
    spent() {
      return __wfBudgetInitialSpent + __wfRunTokens;
    },
    remaining() {
      const total = __wfBudgetTotal;
      if (total === null) return __wfInfinity;
      return __wfMathMax(0, total - (__wfBudgetInitialSpent + __wfRunTokens));
    },
  });
}

function __wfUtf8ByteLength(value) {
  let bytes = 0;
  for (let index = 0; index < value.length; index++) {
    const codeUnit = value.charCodeAt(index);
    if (codeUnit <= 0x7f) {
      bytes += 1;
    } else if (codeUnit <= 0x7ff) {
      bytes += 2;
    } else if (
      codeUnit >= 0xd800 &&
      codeUnit <= 0xdbff &&
      index + 1 < value.length &&
      value.charCodeAt(index + 1) >= 0xdc00 &&
      value.charCodeAt(index + 1) <= 0xdfff
    ) {
      bytes += 4;
      index += 1;
    } else {
      bytes += 3;
    }
  }
  return bytes;
}

function __wfUtf8Prefix(value, maxBytes) {
  if (maxBytes <= 0) return "";
  let bytes = 0;
  let end = 0;
  for (let index = 0; index < value.length;) {
    const codeUnit = value.charCodeAt(index);
    let width;
    let codeUnits = 1;
    if (codeUnit <= 0x7f) {
      width = 1;
    } else if (codeUnit <= 0x7ff) {
      width = 2;
    } else if (
      codeUnit >= 0xd800 &&
      codeUnit <= 0xdbff &&
      index + 1 < value.length &&
      value.charCodeAt(index + 1) >= 0xdc00 &&
      value.charCodeAt(index + 1) <= 0xdfff
    ) {
      width = 4;
      codeUnits = 2;
    } else {
      width = 3;
    }
    if (bytes + width > maxBytes) break;
    bytes += width;
    index += codeUnits;
    end = index;
  }
  return value.slice(0, end);
}

function __wfTruncateUtf8(value, maxBytes, marker = "") {
  if (__wfUtf8ByteLength(value) <= maxBytes) return value;
  const markerBytes = __wfUtf8ByteLength(marker);
  if (markerBytes >= maxBytes) return __wfUtf8Prefix(value, maxBytes);
  return __wfUtf8Prefix(value, maxBytes - markerBytes) + marker;
}

function __wfPromptOptions(options) {
  if (options === null || typeof options !== "object" || __wfArrayIsArray(options)) {
    throw new __wfTypeError("workflow agent prompt options must be an object");
  }
  const effective = { ...options };
  if (effective.schema !== undefined) {
    effective.schema = __wfSanitize(effective.schema, __wfSchemaSanitizeLimits);
  }
  return effective;
}

function __wfAgentOptions(options) {
  const effective = __wfPromptOptions(options);
  if (effective.inputs === undefined) return effective;
  if (effective.inputs === null || typeof effective.inputs !== "object" ||
      __wfArrayIsArray(effective.inputs)) {
    throw new __wfTypeError("workflow agent inputs must be an object of named values");
  }
  const aliases = __wfObjectKeys(effective.inputs);
  if (aliases.length === 0) {
    throw new __wfTypeError(
      "provide at least one named structured value through agent(..., { inputs })",
    );
  }
  for (const alias of aliases) {
    if (alias.trim().length === 0) {
      throw new __wfTypeError("provide a short name for every workflow agent input");
    }
  }
  return effective;
}

function __wfRememberArtifact(value, artifact) {
  if (artifact === null || artifact === undefined) return;
  if (value !== null && typeof value === "object") {
    __wfObjectArtifacts.set(value, artifact);
  }
}

function __wfKnownArtifact(value) {
  if (value !== null && typeof value === "object") return __wfObjectArtifacts.get(value);
  return undefined;
}

function __wfDescribeInputValue(value, depth, path, state) {
  if (depth > __wfInputRecursionGuard) {
    throw new __wfRangeError("use a flatter structured value for workflow inputs");
  }
  const artifact = __wfKnownArtifact(value);
  if (artifact !== undefined) {
    state.artifacts.push({ path: [...path], reference: artifact });
    return null;
  }
  if (value === undefined || value === null) {
    return null;
  }
  if (typeof value === "boolean") {
    return value;
  }
  if (typeof value === "number") {
    if (!__wfNumberIsFinite(value)) throw new __wfTypeError("workflow values must contain finite numbers");
    if (__wfObjectIs(value, -0)) state.negativeZeros.push([...path]);
    return value;
  }
  if (typeof value === "string") {
    return value;
  }
  if (typeof value !== "object") throw new __wfTypeError("workflow values must be JSON-compatible");
  if (state.active.has(value)) throw new __wfTypeError("workflow values must be acyclic JSON-compatible values");
  state.active.add(value);
  let described;
  if (__wfArrayIsArray(value)) {
    described = [];
    for (let index = 0; index < value.length; index++) {
      path.push(index);
      described.push(__wfDescribeInputValue(value[index], depth + 1, path, state));
      path.pop();
    }
  } else {
    described = {};
    for (const key in value) {
      if (!__wfObjectHasOwn.call(value, key)) continue;
      path.push(key);
      const child = __wfDescribeInputValue(value[key], depth + 1, path, state);
      path.pop();
      __wfObjectDefineProperty(described, key, {
        value: child,
        enumerable: true,
        writable: true,
        configurable: true,
      });
    }
  }
  state.active.delete(value);
  return described;
}

async function __wfPrepareAgentInputs(options) {
  if (options.inputs === undefined) return options;
  const references = {};
  const preparedObjects = new __wfWeakMap();
  for (const [alias, value] of __wfObjectEntries(options.inputs)) {
    let reference = __wfKnownArtifact(value);
    if (reference === undefined && value !== null && typeof value === "object") {
      reference = preparedObjects.get(value);
    }
    if (reference !== undefined) {
      __wfObjectDefineProperty(references, alias, {
        value: reference,
        enumerable: true,
        writable: true,
        configurable: true,
      });
      continue;
    }
    const state = {
      active: new __wfWeakSet(),
      artifacts: [],
      negativeZeros: [],
    };
    const descriptor = {
      value: __wfDescribeInputValue(value, 1, [], state),
      artifacts: state.artifacts,
      negativeZeros: state.negativeZeros,
    };
    try {
      reference = await __wfHostInputArtifact({ descriptor });
    } catch (error) {
      throw __wfHostError(error);
    }
    if (value !== null && typeof value === "object") {
      preparedObjects.set(value, reference);
    }
    __wfObjectDefineProperty(references, alias, {
      value: reference,
      enumerable: true,
      writable: true,
      configurable: true,
    });
  }
  return { ...options, inputs: references };
}

function __wfHostAgentOptions(options) {
  const withoutInputs = { ...options };
  const inputs = withoutInputs.inputs;
  delete withoutInputs.inputs;
  const sanitized = __wfSanitize(withoutInputs, __wfValueSanitizeLimits);
  if (inputs !== undefined) sanitized.inputs = inputs;
  return sanitized;
}

function __wfEnsureProgressText(field, value) {
  if (typeof value !== "string") throw new __wfTypeError(`${field} must be a string`);
  if (__wfUtf8ByteLength(value) > __wfMaxProgressTextBytes) {
    throw new __wfRangeError(`use a concise ${field}`);
  }
}

function __wfBuildApi() {
  function __wfInvokeAgent(apiName, prompt, options, resultMode) {
    const promise = (async () => {
    if (typeof prompt !== "string" || prompt.trim().length === 0) {
      throw new __wfTypeError(`${apiName}() expects a non-empty string prompt`);
    }
    if (options === null || typeof options !== "object" || __wfArrayIsArray(options)) {
      throw new __wfTypeError(`${apiName}() options must be an object`);
    }
    for (const [field, value] of [
      ["workflow agent label", options.label],
      ["workflow phase title", options.phase],
    ]) {
      if (value !== undefined && value !== null) __wfEnsureProgressText(field, value);
    }
    let effectiveOptions = __wfAgentOptions(options);
    if (effectiveOptions.label === null) delete effectiveOptions.label;
    if (effectiveOptions.phase === null) delete effectiveOptions.phase;
    const explicitPhase = effectiveOptions.phase;
    if (__wfChildMode) {
      if (explicitPhase === undefined) effectiveOptions.phase = __wfPhaseTitle;
    } else if (explicitPhase === undefined && __wfPhaseTitle !== undefined) {
      effectiveOptions.phase = __wfPhaseTitle;
    }
    let phaseTitle;
    let phaseIndex;
    if (__wfChildMode && explicitPhase === undefined) {
      phaseTitle = __wfPhaseTitle;
      phaseIndex = __wfPhaseIndex;
    } else {
      phaseTitle = effectiveOptions.phase;
      phaseIndex = __wfResolvePhase(phaseTitle, true);
    }
    if (
      (!__wfChildMode || explicitPhase !== undefined || __wfChildPhaseSet) &&
      (effectiveOptions.model === undefined || effectiveOptions.model === null)
    ) {
      const phaseModel = __wfPhaseModel(phaseIndex);
      if (phaseModel !== undefined) effectiveOptions.model = phaseModel;
    }
    const invocation = __wfAgentInvocation();
    effectiveOptions = await __wfPrepareAgentInputs(effectiveOptions);
    let response;
    try {
      response = await __wfHostAgent({
        index: invocation.index,
        invocationId: invocation.invocationId,
        prompt,
        options: __wfHostAgentOptions(effectiveOptions),
        phaseIndex: phaseIndex ?? null,
        phaseTitle: phaseTitle ?? null,
        resultMode,
      });
    } catch (error) {
      throw __wfHostError(error);
    }
    __wfRunTokens += response.tokens || 0;
    const value = __wfDeepFreeze(response.value);
    __wfRememberArtifact(value, response.artifact);
      return value;
    })();
    return promise;
  }

  function agent(prompt, options = {}) {
    return __wfInvokeAgent("agent", prompt, options, "value");
  }

  function agentSettled(prompt, options = {}) {
    return __wfInvokeAgent("agentSettled", prompt, options, "settled");
  }

  async function parallel(thunks, options = {}) {
    if (!__wfArrayIsArray(thunks)) throw new __wfTypeError("parallel() expects an array of functions");
    if (thunks.length > __wfMaxItems) {
      throw new __wfRangeError("pass a focused work set to parallel(); split larger work across additional calls");
    }
    if (options === null || typeof options !== "object" || __wfArrayIsArray(options)) {
      throw new __wfTypeError("parallel() options must be an object");
    }
    for (const key of __wfObjectKeys(options)) {
      if (key !== "requireAll") throw new __wfTypeError(`parallel() received unknown option ${key}`);
    }
    if (options.requireAll !== undefined && typeof options.requireAll !== "boolean") {
      throw new __wfTypeError("parallel() requireAll must be a boolean");
    }
    for (const thunk of thunks) {
      if (typeof thunk !== "function") {
        throw new __wfTypeError("parallel() expects functions; wrap calls as () => agent(...)");
      }
    }
    const group = __wfAllocateInvocationGroup("parallel");
    const scopes = thunks.map((_, index) => __wfReserveAgentScope(`${group}/item:${index}`));
    const settled = await __wfPromiseAllSettled(thunks.map((thunk, index) =>
      __wfPromiseResolve().then(() => __wfWithInvocationScope(scopes[index], thunk))
    ));
    const failures = settled
      .map((entry, index) => {
        if (entry.status === "rejected") return { index, reason: entry.reason };
        if (options.requireAll && entry.value === null) {
          return { index, reason: "agent returned null" };
        }
        return null;
      })
      .filter(Boolean);
    const runLevelFailure = failures.find(({ reason }) => __wfIsRunLevelError(reason));
    if (runLevelFailure !== undefined) {
      throw runLevelFailure.reason;
    }
    if (options.requireAll && failures.length > 0) {
      const details = failures.map(({ index, reason }) =>
        `[${index}] ${__wfTruncateUtf8(__wfErrorText(reason), 128, "...")}`
      ).join("; ");
      const message = __wfTruncateUtf8(
        `WorkflowParallelError: parallel(requireAll) failed for ${failures.length}/${thunks.length} items: ${details}`,
        __wfMaxParallelErrorBytes,
        "...",
      );
      throw __wfRunLevelError(message);
    }
    return settled.map((entry, index) => {
      if (entry.status === "fulfilled") return entry.value;
      log(__wfTruncateUtf8(`parallel[${index}] failed: ${__wfErrorText(entry.reason)}`, 256, "..."));
      return null;
    });
  }

  async function pipeline(items, ...stages) {
    if (!__wfArrayIsArray(items)) throw new __wfTypeError("pipeline() expects an array as its first argument");
    if (items.length > __wfMaxItems) {
      throw new __wfRangeError("pass a focused work set to pipeline(); split larger work across additional calls");
    }
    for (const stage of stages) {
      if (typeof stage !== "function") throw new __wfTypeError("pipeline() stages must be functions");
    }
    const group = __wfAllocateInvocationGroup("pipeline");
    const scopes = stages.map((_, stageIndex) => items.map((_, itemIndex) =>
      __wfReserveAgentScope(`${group}/stage:${stageIndex}/item:${itemIndex}`)
    ));
    const settled = await __wfPromiseAllSettled(items.map(async (originalItem, index) => {
      let previous = originalItem;
      for (let stageIndex = 0; stageIndex < stages.length; stageIndex++) {
        if (previous === null) break;
        previous = await __wfWithInvocationScope(scopes[stageIndex][index], () =>
          stages[stageIndex](previous, originalItem, index)
        );
      }
      return previous;
    }));
    const runLevelFailure = settled.find((entry) =>
      entry.status === "rejected" && __wfIsRunLevelError(entry.reason)
    );
    if (runLevelFailure !== undefined) {
      throw runLevelFailure.reason;
    }
    return settled.map((entry, index) => {
      if (entry.status === "fulfilled") return entry.value;
      log(`pipeline[${index}] failed: ${__wfErrorText(entry.reason)}`);
      return null;
    });
  }

  function phase(title) {
    if (typeof title !== "string" || title.trim().length === 0) {
      throw new __wfTypeError("phase() expects a non-empty string");
    }
    __wfEnsureProgressText("workflow phase title", title);
    if (__wfChildMode) {
      __wfPhaseIndex = __wfResolvePhase(title);
      __wfPhaseTitle = title;
      __wfChildPhaseSet = true;
      return;
    }
    __wfPhaseIndex = __wfResolvePhase(title);
    __wfPhaseTitle = title;
    __wfNotify({ type: "workflow_phase", index: __wfPhaseIndex, title, kind: "active" });
  }

  function log(message) {
    __wfNotify({ type: "workflow_log", message: __wfString(message) });
  }

  function workflow(nameOrRef, ...rest) {
    const argsPresent = rest.length > 0;
    const childArgs = argsPresent ? rest[0] : null;
    const promise = (async () => {
      if (__wfChildMode) {
        throw new __wfError("call workflow() from the root workflow");
      }
      let response;
      try {
        response = await __wfHostChild({
          invocationId: __wfChildInvocation(),
          nameOrRef: __wfSanitize(nameOrRef, __wfValueSanitizeLimits),
          args: __wfSanitize(childArgs, __wfValueSanitizeLimits),
          argsPresent,
          phaseIndex: __wfPhaseIndex ?? null,
          phaseTitle: __wfPhaseTitle ?? null,
        });
      } catch (error) {
        throw __wfHostError(error);
      }
      __wfRunTokens += response.tokens || 0;
      const value = __wfDeepFreeze(response.value);
      __wfRememberArtifact(value, response.artifact);
      return value;
    })();
    return promise;
  }

  async function listInputs() {
    const files = await __wfHostDeclaredInput({ action: "list" });
    return __wfDeepFreeze(files);
  }

  async function readInput(path) {
    if (typeof path !== "string" || path.length === 0) {
      throw new __wfTypeError("readInput() expects a non-empty workspace-relative path");
    }
    const file = await __wfHostDeclaredInput({ action: "read", path });
    return file.content;
  }

  return __wfObjectFreeze({
    agent,
    agentSettled,
    parallel,
    pipeline,
    phase,
    log,
    workflow,
    listInputs,
    readInput,
  });
}

const __wfOriginalDate = Date;
function __wfDate(...values) {
  if (!new.target) throw new __wfError("construct dates with `new Date(explicitValue)`");
  if (values.length === 0) throw new __wfError("construct dates with an explicit argument");
  return __wfReflectConstruct(__wfOriginalDate, values, __wfOriginalDate);
}
__wfObjectDefineProperties(__wfDate, {
  now: { value: () => { throw new __wfError("provide the current time through workflow args"); } },
  parse: { value: __wfOriginalDate.parse },
  UTC: { value: __wfOriginalDate.UTC },
  prototype: { value: __wfOriginalDate.prototype },
});
__wfObjectDefineProperty(__wfOriginalDate.prototype, "constructor", {
  value: __wfDate,
  writable: false,
  configurable: false,
});
__wfObjectFreeze(__wfOriginalDate.prototype);
__wfObjectDefineProperty(globalThis, "Date", {
  value: __wfObjectFreeze(__wfDate),
  writable: false,
  configurable: false,
});
__wfObjectDefineProperty(Math, "random", {
  value: () => { throw new __wfError("provide random values through workflow args"); },
});

for (const name of [
  "ShadowRealm",
  "WebAssembly",
  "FinalizationRegistry",
  "WeakRef",
  "Atomics",
  "SharedArrayBuffer",
  "Temporal",
  "queueMicrotask",
  "$vm",
]) {
  try { delete globalThis[name]; } catch (_) { globalThis[name] = undefined; }
}
__wfObjectDefineProperty(globalThis, "then", { value: undefined, writable: false, configurable: false });

function __wfFreezePrototypeChain(value) {
  let prototype = __wfObjectGetPrototypeOf(value);
  while (prototype && prototype !== __wfObject.prototype && prototype !== Function.prototype) {
    __wfObjectFreeze(prototype);
    prototype = __wfObjectGetPrototypeOf(prototype);
  }
}

for (const value of [
  [][Symbol.iterator](),
  new __wfMap()[Symbol.iterator](),
  new __wfSet()[Symbol.iterator](),
  ""[Symbol.iterator](),
  (function* () {})(),
  (async function* () {})(),
  function* () {},
  async function () {},
  async function* () {},
  Uint8Array.prototype,
]) {
  __wfFreezePrototypeChain(value);
}

for (const value of [
  __wfObjectGetPrototypeOf(function* () {}).constructor,
  __wfObjectGetPrototypeOf(async function () {}).constructor,
  __wfObjectGetPrototypeOf(async function* () {}).constructor,
  __wfObjectGetPrototypeOf(Uint8Array),
]) {
  if (value && value.prototype) __wfObjectFreeze(value.prototype);
  if (value) __wfObjectFreeze(value);
}

for (const name of __wfObjectGetOwnPropertyNames(Intl)) {
  const value = Intl[name];
  if (typeof value !== "function") continue;
  if (value.prototype) __wfObjectFreeze(value.prototype);
  __wfObjectFreeze(value);
}

for (const value of [
  Object, Function, Array, Number, BigInt, Boolean, String, RegExp, Error, AggregateError,
  EvalError, RangeError, ReferenceError, SyntaxError, TypeError, URIError, SuppressedError,
  Map, Set, WeakMap, WeakSet, Promise, Symbol, ArrayBuffer, DataView, DisposableStack,
  AsyncDisposableStack, Iterator, Uint8Array, Uint8ClampedArray, Uint16Array, Uint32Array,
  Int8Array, Int16Array, Int32Array, Float16Array, Float32Array, Float64Array,
  BigInt64Array, BigUint64Array,
]) {
  if (value && value.prototype) __wfObjectFreeze(value.prototype);
  if (value) __wfObjectFreeze(value);
}
for (const value of [JSON, Math, Reflect, Proxy, Intl]) __wfObjectFreeze(value);
for (const name of [
  "Object", "Array", "Promise", "JSON", "WeakSet", "WeakMap", "Set", "Map",
  "Error", "TypeError", "RangeError", "String", "Number", "Math", "Reflect",
]) {
  try {
    __wfObjectDefineProperty(globalThis, name, {
      value: globalThis[name],
      writable: false,
      configurable: false,
    });
  } catch (_) {}
}
