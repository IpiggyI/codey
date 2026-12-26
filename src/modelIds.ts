export const AUTO_REVIEW_MODEL = "codex-auto-review";

// 后端只折叠 ASCII 大小写，保留其余模型 ID 字符。
export const modelKey = (model: string) =>
  model.trim().replace(/[A-Z]+/g, (ascii) => ascii.toLowerCase());

// 渠道 ID 可以是 constructor 或 __proto__，只读取配置本身的属性。
export function modelSetting<T>(settings: Record<string, T> | undefined, key: string): T | undefined {
  return settings && Object.prototype.hasOwnProperty.call(settings, key) ? settings[key] : undefined;
}

export const modelIdsEqual = (left: string, right: string) =>
  modelKey(left) === modelKey(right);

export const includesModelId = (
  models: readonly string[],
  expected: string,
) => {
  const expectedKey = modelKey(expected);
  return Boolean(expectedKey) && models.some((model) => modelKey(model) === expectedKey);
};

export const withoutModelId = (
  models: readonly string[],
  excluded: string,
) => {
  const excludedKey = modelKey(excluded);
  return models.filter((model) => modelKey(model) !== excludedKey);
};

export const partitionModelIdsByKey = (
  models: readonly string[],
  matchingKeys: ReadonlySet<string>,
) => {
  const matching: string[] = [];
  const remaining: string[] = [];
  for (const model of models) {
    (matchingKeys.has(modelKey(model)) ? matching : remaining).push(model);
  }
  return { matching, remaining };
};

export const uniqueModelIds = (models: readonly string[]) => {
  const seenKeys = new Set<string>();
  return models.reduce<string[]>((unique, model) => {
    const normalized = model.trim();
    const key = modelKey(normalized);
    if (key && !seenKeys.has(key)) {
      seenKeys.add(key);
      unique.push(normalized);
    }
    return unique;
  }, []);
};

export function orderModelIds(models: readonly string[], order: readonly string[], matchAliases = false) {
  const positions = new Map(order.map((model, index) => [modelKey(model), index]));
  const position = (model: string) => {
    const key = modelKey(model);
    const separator = key.indexOf("/");
    return positions.get(key) ?? (matchAliases && separator > 0
      ? positions.get(key.slice(separator + 1).trim()) : undefined) ?? positions.size;
  };
  return uniqueModelIds(models).sort((left, right) => position(left) - position(right));
}

export function moveModelId(models: readonly string[], model: string, targetModel: string) {
  const index = models.findIndex((item) => modelIdsEqual(item, model));
  const target = models.findIndex((item) => modelIdsEqual(item, targetModel));
  if (index < 0 || target < 0 || index === target) return [...models];
  const next = [...models];
  next.splice(target, 0, next.splice(index, 1)[0]);
  return next;
}
