// Exercises @tanstack/query-core through its shipped modern ESM entry:
// QueryClient lifecycle, deterministic successful and failing queries,
// observers and subscriptions, mutations, invalidation, hydration, managers,
// and utility helpers. Deterministic: retries disabled, infinite gcTime.
import assert from "node:assert/strict";
import {
  CancelledError,
  InfiniteQueryObserver,
  MutationCache,
  MutationObserver,
  QueriesObserver,
  QueryCache,
  QueryClient,
  QueryObserver,
  dehydrate,
  experimental_streamedQuery,
  focusManager,
  hashKey,
  hydrate,
  isCancelledError,
  matchMutation,
  matchQuery,
  noop,
  notifyManager,
  onlineManager,
  partialMatchKey,
  replaceEqualDeep,
  shouldThrowError,
} from "/bench/pkg/build/modern/index.js";

const events = [];

const makeClient = () =>
  new QueryClient({
    queryCache: new QueryCache({
      onError: () => events.push("query-error"),
      onSuccess: () => events.push("query-success"),
      onSettled: () => events.push("query-settled"),
    }),
    mutationCache: new MutationCache({
      onError: () => events.push("mutation-error"),
      onSuccess: () => events.push("mutation-success"),
      onMutate: () => events.push("mutation-start"),
      onSettled: () => events.push("mutation-settled"),
    }),
    defaultOptions: {
      queries: { retry: false, gcTime: Infinity, staleTime: 0 },
      mutations: { retry: false, gcTime: Infinity },
    },
  });

const flushMicrotasks = async () => {
  for (let i = 0; i < 6; i += 1) {
    await Promise.resolve();
  }
};

const client = makeClient();
client.mount();

// Successful query, defaults, cache reads/writes, invalidation, refetch.
client.setQueryDefaults(["defaulted"], { queryFn: async () => "from-default" });
const defaulted = await client.fetchQuery({ queryKey: ["defaulted"] });
assert.equal(defaulted, "from-default");

let fetchCount = 0;
const items = await client.fetchQuery({
  queryKey: ["items"],
  queryFn: async () => {
    fetchCount += 1;
    return [1, 2];
  },
});
assert.deepEqual(items, [1, 2]);
assert.deepEqual(client.getQueryData(["items"]), [1, 2]);

client.setQueryData(["items"], (old) => [...old, 3]);
assert.deepEqual(client.getQueryData(["items"]), [1, 2, 3]);

client.setQueriesData({ queryKey: ["defaulted"] }, (old) => `${old}!`);
assert.equal(client.getQueriesData({ queryKey: ["defaulted"] }).length, 1);
assert.ok(client.getQueryState(["defaulted"]));

const ensured = await client.ensureQueryData({
  queryKey: ["ensured"],
  queryFn: async () => "ok",
});
assert.equal(ensured, "ok");

await client.invalidateQueries({ queryKey: ["items"] });
await client.refetchQueries({ queryKey: ["items"] });
assert.ok(fetchCount >= 2);

// Deterministic failing query.
await assert.rejects(
  client.fetchQuery({
    queryKey: ["failing"],
    queryFn: async () => {
      throw new Error("expected query failure");
    },
  }),
  /expected query failure/,
);

// Infinite query via client API.
const ensuredInf = await client.ensureInfiniteQueryData({
  queryKey: ["inf-ensure"],
  queryFn: async ({ pageParam }) => `p${pageParam}`,
  initialPageParam: 0,
  getNextPageParam: () => undefined,
});
assert.deepEqual(ensuredInf.pages, ["p0"]);

const multiInf = await client.fetchInfiniteQuery({
  queryKey: ["inf-multi"],
  queryFn: async ({ pageParam }) => pageParam,
  initialPageParam: 1,
  getNextPageParam: (last) => (last < 3 ? last + 1 : undefined),
  pages: 3,
});
assert.deepEqual(multiInf.pages, [1, 2, 3]);

// QueryObserver subscription and refetch.
const seenQueryStatuses = [];
const queryObserver = new QueryObserver(client, {
  queryKey: ["observed"],
  queryFn: async () => [10, 20],
  select: (list) => list.length,
});
const unsubQuery = queryObserver.subscribe((result) => {
  seenQueryStatuses.push(result.status);
});
const refetchResult = await queryObserver.refetch();
assert.equal(refetchResult.data, 2);
queryObserver.setOptions({
  queryKey: ["observed"],
  queryFn: async () => [10],
  enabled: true,
});
assert.ok(queryObserver.getOptimisticResult({ queryKey: ["observed"], queryFn: async () => [] }));
assert.ok(queryObserver.getCurrentResult());
unsubQuery();

// InfiniteQueryObserver subscription and paging.
const infObserver = new InfiniteQueryObserver(client, {
  queryKey: ["inf-obs"],
  queryFn: async ({ pageParam }) => ({ page: pageParam }),
  initialPageParam: 0,
  getNextPageParam: (last) => (last.page < 2 ? last.page + 1 : undefined),
  getPreviousPageParam: (first) => (first.page > 0 ? first.page - 1 : undefined),
});
const unsubInf = infObserver.subscribe(() => {});
await infObserver.refetch();
const nextPage = await infObserver.fetchNextPage();
assert.equal(nextPage.data.pages.length, 2);
await infObserver.fetchPreviousPage();
unsubInf();

// MutationObserver: successful and failing mutations.
const mutationStatuses = [];
const mutObserver = new MutationObserver(client, {
  mutationKey: ["double"],
  mutationFn: async (value) => value * 2,
  onSuccess: () => client.invalidateQueries({ queryKey: ["items"] }),
});
const unsubMut = mutObserver.subscribe((result) => {
  mutationStatuses.push(result.status);
});
const doubled = await mutObserver.mutate(21);
assert.equal(doubled, 42);
mutObserver.reset();
unsubMut();

const failingMutObserver = new MutationObserver(client, {
  mutationFn: async () => {
    throw new Error("expected mutation failure");
  },
});
await assert.rejects(failingMutObserver.mutate(1), /expected mutation failure/);

// QueriesObserver across multiple queries.
const queriesObserver = new QueriesObserver(client, [
  { queryKey: ["multi-1"], queryFn: async () => 1 },
  { queryKey: ["multi-2"], queryFn: async () => 2 },
]);
const unsubQueries = queriesObserver.subscribe(() => {});
await flushMicrotasks();
queriesObserver.setQueries([{ queryKey: ["multi-1"], queryFn: async () => 1 }]);
assert.equal(queriesObserver.getCurrentResult().length, 1);
unsubQueries();

// Hydration round-trip.
const dehydrated = dehydrate(client, { shouldDehydrateQuery: () => true });
assert.ok(dehydrated.queries.length > 0);
const hydratedClient = makeClient();
hydrate(hydratedClient, dehydrated);
assert.deepEqual(hydratedClient.getQueryData(["items"]), [1, 2]);
hydratedClient.clear();

// Cache inspection and client cleanup helpers.
assert.equal(client.isFetching(), 0);
assert.equal(client.isMutating(), 0);
assert.ok(client.getQueryCache().find({ queryKey: ["defaulted"] }));
assert.ok(client.getQueryCache().findAll({ type: "all" }).length > 0);
assert.ok(client.getMutationCache().findAll().length > 0);
assert.ok(client.getDefaultOptions());
client.setDefaultOptions({ queries: { retry: false, gcTime: Infinity } });
assert.ok(client.getQueryDefaults(["defaulted"]));
client.setMutationDefaults(["m"], { mutationFn: async (x) => x });
assert.ok(client.getMutationDefaults(["m"]));
assert.ok(client.defaultQueryOptions({ queryKey: ["x"] }));
await client.resetQueries({ queryKey: ["ensured"] });
client.removeQueries({ queryKey: ["ensured"] });
await client.cancelQueries();
await client.resumePausedMutations();

// Managers and utilities.
focusManager.setFocused(false);
focusManager.setFocused(true);
assert.equal(focusManager.isFocused(), true);
const removeFocus = focusManager.setEventListener((handle) => {
  handle(true);
  return () => {};
});
if (typeof removeFocus === "function") removeFocus();

onlineManager.setOnline(false);
onlineManager.setOnline(true);
assert.equal(onlineManager.isOnline(), true);
onlineManager.setEventListener((setOnline) => {
  setOnline(true);
  return () => {};
});

notifyManager.batch(() => notifyManager.schedule(() => {}));
notifyManager.batchCalls((x) => x)(1);
notifyManager.setNotifyFunction((fn) => fn());
notifyManager.setBatchNotifyFunction((fn) => fn());

assert.equal(hashKey(["a", { b: 1, a: 2 }]), hashKey(["a", { a: 2, b: 1 }]));
assert.equal(partialMatchKey(["a", { b: 1 }], ["a"]), true);
assert.deepEqual(replaceEqualDeep({ a: [1, { b: 2 }] }, { a: [1, { b: 2 }] }), { a: [1, { b: 2 }] });
assert.deepEqual(replaceEqualDeep({ a: 1 }, { a: 2 }), { a: 2 });

const queryObj = client.getQueryCache().find({ queryKey: ["defaulted"] });
assert.equal(
  matchQuery(
    { queryKey: ["defaulted"], exact: true, type: "all", stale: false, predicate: () => true, fetchStatus: "idle" },
    queryObj,
  ),
  true,
);
const mutationObj = client.getMutationCache().build(client, {
  mutationKey: ["built"],
  mutationFn: async () => 1,
});
assert.equal(
  matchMutation({ mutationKey: ["built"], status: "idle", predicate: () => true }, mutationObj),
  true,
);
assert.equal(isCancelledError(new CancelledError()), true);
assert.equal(shouldThrowError(true, [new Error("x")]), true);
noop();

if (experimental_streamedQuery) {
  const streamFn = experimental_streamedQuery({
    streamFn: async function* () {
      yield 1;
      yield 2;
    },
  });
  const streamed = await client.fetchQuery({ queryKey: ["stream"], queryFn: streamFn });
  assert.deepEqual(streamed, [1, 2]);
}

assert.ok(events.includes("query-success"));
assert.ok(events.includes("query-error"));
assert.ok(events.includes("mutation-success"));
assert.ok(events.includes("mutation-error"));
assert.ok(seenQueryStatuses.length > 0);
assert.ok(mutationStatuses.includes("success"));

client.clear();
client.unmount();
