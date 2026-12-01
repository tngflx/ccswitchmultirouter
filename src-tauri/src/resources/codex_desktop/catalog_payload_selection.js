const normalizedCatalogProvider = (value) =>
  typeof value === "string" && value.trim() ? value.trim() : null;
const catalogRevision = (payload) => payload?.catalogRevision ?? null;
const equalCatalogRows = (left, right) =>
  left === right ||
  (Array.isArray(left) &&
    Array.isArray(right) &&
    left.length === right.length &&
    left.every(
      (row, index) =>
        row === right[index] ||
        JSON.stringify(row) === JSON.stringify(right[index]),
    ));
const sameCatalogProjection = (previous, next) =>
  previous === next ||
  (normalizedCatalogProvider(previous?.modelProvider) ===
    normalizedCatalogProvider(next?.modelProvider) &&
    catalogRevision(previous) === catalogRevision(next) &&
    previous?.catalogReleased === next?.catalogReleased &&
    previous?.catalogAvailable === next?.catalogAvailable &&
    previous?.defaultModel === next?.defaultModel &&
    equalCatalogRows(previous?.modelNames, next?.modelNames) &&
    equalCatalogRows(previous?.models, next?.models));
const selectCatalogPayload = (previousPayload, incomingPayload) => {
  if (incomingPayload?.catalogReleased === true) return incomingPayload;
  const incomingProvider = normalizedCatalogProvider(
    incomingPayload?.modelProvider,
  );
  const previousProvider = normalizedCatalogProvider(
    previousPayload?.modelProvider,
  );
  const preservePreviousCatalog =
    incomingPayload?.catalogAvailable !== true &&
    previousPayload?.catalogAvailable === true &&
    incomingProvider !== null &&
    incomingProvider === previousProvider &&
    catalogRevision(incomingPayload) === catalogRevision(previousPayload);
  if (!preservePreviousCatalog) return incomingPayload;
  return {
    ...incomingPayload,
    defaultModel: previousPayload.defaultModel,
    modelNames: Array.isArray(previousPayload.modelNames)
      ? [...previousPayload.modelNames]
      : [],
    models: Array.isArray(previousPayload.models)
      ? [...previousPayload.models]
      : [],
    catalogAvailable: true,
  };
};
