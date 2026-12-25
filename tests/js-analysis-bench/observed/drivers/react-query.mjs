// Exercises @tanstack/react-query through its shipped modern ESM entry under a
// minimal jsdom environment and React 19 createRoot + act(). Deterministic:
// retries off, infinite gcTime, local resolved promises, no clock dependence.
import assert from "node:assert/strict";
import { JSDOM } from "jsdom";

const dom = new JSDOM("<!doctype html><html><body><div id='root'></div></body></html>", {
  pretendToBeVisual: true,
  url: "http://localhost/",
});
const win = dom.window;
for (const key of Object.getOwnPropertyNames(win)) {
  if (key in globalThis) continue;
  try {
    globalThis[key] = win[key];
  } catch {
    // Non-configurable globals stay as Node defines them.
  }
}
globalThis.window = win;
globalThis.document = win.document;
try {
  Object.defineProperty(globalThis, "navigator", { value: win.navigator, configurable: true });
} catch {
  // Keep Node's navigator if non-configurable.
}
globalThis.IS_REACT_ACT_ENVIRONMENT = true;

try {
  const React = (await import("react")).default;
  const { act } = React;
  const { createRoot } = await import("react-dom/client");
  const RQ = await import("/bench/pkg/build/modern/index.js");

  const h = React.createElement;
  const {
    HydrationBoundary,
    IsRestoringProvider,
    QueryClient,
    QueryClientProvider,
    QueryErrorResetBoundary,
    dehydrate,
    infiniteQueryOptions,
    keepPreviousData,
    mutationOptions,
    queryOptions,
    skipToken,
    useInfiniteQuery,
    useIsFetching,
    useIsMutating,
    useIsRestoring,
    useMutation,
    useMutationState,
    usePrefetchInfiniteQuery,
    usePrefetchQuery,
    useQueries,
    useQuery,
    useQueryClient,
    useQueryErrorResetBoundary,
    useSuspenseInfiniteQuery,
    useSuspenseQueries,
    useSuspenseQuery,
  } = RQ;

  const makeClient = () =>
    new QueryClient({
      defaultOptions: {
        queries: { retry: false, gcTime: Infinity, staleTime: 0 },
        mutations: { retry: false, gcTime: Infinity },
      },
    });

  const flush = async () => {
    for (let i = 0; i < 4; i += 1) {
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 0));
      });
    }
  };

  const mount = async (client, element) => {
    const container = document.createElement("div");
    document.body.appendChild(container);
    const root = createRoot(container);
    await act(async () => {
      root.render(h(QueryClientProvider, { client }, element));
    });
    await flush();
    return {
      container,
      rerender: async (nextElement) => {
        await act(async () => {
          root.render(h(QueryClientProvider, { client }, nextElement));
        });
        await flush();
      },
      unmount: async () => {
        await act(async () => {
          root.unmount();
        });
        container.remove();
      },
    };
  };

  const todos = [
    { id: 1, title: "alpha" },
    { id: 2, title: "beta" },
  ];
  const fetchTodos = async () => todos.slice();
  const fetchTodo = async ({ queryKey }) => todos.find((item) => item.id === queryKey[1]) ?? null;

  // useQuery, queryOptions, skipToken, failing query, useIsFetching.
  {
    const client = makeClient();
    const seen = {};
    function TodosView() {
      const list = useQuery({
        queryKey: ["todos"],
        queryFn: fetchTodos,
        select: (rows) => rows.map((row) => row.title),
      });
      const single = useQuery(
        queryOptions({
          queryKey: ["todo", 1],
          queryFn: fetchTodo,
          placeholderData: keepPreviousData,
        }),
      );
      const skipped = useQuery({ queryKey: ["skipped"], queryFn: skipToken });
      const failing = useQuery({
        queryKey: ["failing"],
        queryFn: async () => {
          throw new Error("expected query error");
        },
      });
      const fetching = useIsFetching();
      seen.list = list.data;
      seen.single = single.data;
      seen.skipped = skipped.fetchStatus;
      seen.failing = failing.status;
      seen.fetching = fetching;
      return h("div", null, (list.data ?? []).join(","));
    }
    const mounted = await mount(client, h(TodosView));
    assert.deepEqual(seen.list, ["alpha", "beta"]);
    assert.equal(seen.single?.title, "alpha");
    assert.equal(seen.skipped, "idle");
    assert.equal(seen.failing, "error");
    assert.equal(mounted.container.textContent, "alpha,beta");
    await act(async () => {
      await client.invalidateQueries({ queryKey: ["todos"] });
    });
    await flush();
    await mounted.unmount();
    client.clear();
  }

  // useMutation, mutationOptions, useQueryClient, useIsMutating, useMutationState.
  {
    const client = makeClient();
    const successes = [];
    let api;
    function MutationView() {
      const qc = useQueryClient();
      const add = useMutation({
        mutationKey: ["add"],
        mutationFn: async (title) => {
          todos.push({ id: todos.length + 1, title });
          return title;
        },
        onMutate: async (title) => {
          await qc.cancelQueries({ queryKey: ["todos"] });
          const previous = qc.getQueryData(["todos"]);
          qc.setQueryData(["todos"], (old = []) => [...old, { id: 99, title }]);
          return { previous };
        },
        onError: (_err, _vars, ctx) => {
          if (ctx) qc.setQueryData(["todos"], ctx.previous);
        },
        onSuccess: (title) => successes.push(title),
        onSettled: () => qc.invalidateQueries({ queryKey: ["todos"] }),
      });
      const failing = useMutation(
        mutationOptions({
          mutationKey: ["fail-mut"],
          mutationFn: async () => {
            throw new Error("expected mutation error");
          },
        }),
      );
      const mutating = useIsMutating();
      const variables = useMutationState({
        filters: { status: "success" },
        select: (mutation) => mutation.state.variables,
      });
      api = { add, failing, mutating, variables };
      return h("span", null, String(variables.length));
    }
    const mounted = await mount(client, h(MutationView));
    await act(async () => {
      api.add.mutate("gamma");
    });
    await flush();
    let asyncResult;
    await act(async () => {
      asyncResult = await api.add.mutateAsync("delta");
    });
    assert.equal(asyncResult, "delta");
    let caughtError;
    await act(async () => {
      try {
        await api.failing.mutateAsync();
      } catch (err) {
        caughtError = err;
      }
    });
    assert.match(caughtError?.message ?? "", /expected mutation error/);
    await act(async () => {
      api.add.reset();
    });
    await flush();
    assert.deepEqual(successes, ["gamma", "delta"]);
    await mounted.unmount();
    client.clear();
  }

  // useInfiniteQuery + infiniteQueryOptions.
  {
    const client = makeClient();
    let api;
    const makePage = (start) => ({
      items: [start, start + 1],
      next: start < 6 ? start + 2 : undefined,
      prev: start > 0 ? start - 2 : undefined,
    });
    function InfiniteView() {
      const q = useInfiniteQuery(
        infiniteQueryOptions({
          queryKey: ["pages"],
          queryFn: async ({ pageParam }) => makePage(pageParam),
          initialPageParam: 2,
          getNextPageParam: (last) => last.next,
          getPreviousPageParam: (first) => first.prev,
          maxPages: 3,
        }),
      );
      api = q;
      return h("div", null, String(q.data?.pages.length ?? 0));
    }
    const mounted = await mount(client, h(InfiniteView));
    await act(async () => {
      await api.fetchNextPage();
    });
    await act(async () => {
      await api.fetchPreviousPage();
    });
    await flush();
    assert.equal(api.data.pages.length, 3);
    await mounted.unmount();
    client.clear();
  }

  // useQueries with combine and re-render.
  {
    const client = makeClient();
    let combined = [];
    function MultiView() {
      combined = useQueries({
        queries: [1, 2].map((id) => ({ queryKey: ["todo", id], queryFn: fetchTodo })),
        combine: (results) => results.map((entry) => entry.data?.title ?? ""),
      });
      return h("span", null, combined.join("|"));
    }
    const mounted = await mount(client, h(MultiView));
    assert.deepEqual(combined, ["alpha", "beta"]);
    await mounted.rerender(h(MultiView));
    await mounted.unmount();
    client.clear();
  }

  // Suspense hooks, prefetch hooks, IsRestoringProvider, QueryErrorResetBoundary.
  {
    const client = makeClient();
    await client.prefetchQuery({ queryKey: ["s"], queryFn: async () => 10 });
    await client.prefetchInfiniteQuery({
      queryKey: ["si"],
      queryFn: async ({ pageParam }) => pageParam,
      initialPageParam: 0,
      getNextPageParam: () => undefined,
    });
    let restoringValue;
    function SuspenseView() {
      const a = useSuspenseQuery({ queryKey: ["s"], queryFn: async () => 10 });
      const b = useSuspenseInfiniteQuery({
        queryKey: ["si"],
        queryFn: async ({ pageParam }) => pageParam,
        initialPageParam: 0,
        getNextPageParam: () => undefined,
      });
      const c = useSuspenseQueries({
        queries: [{ queryKey: ["s"], queryFn: async () => 10 }],
      });
      return h("i", null, `${a.data}-${b.data.pages.length}-${c[0].data}`);
    }
    function PrefetchView() {
      usePrefetchQuery({ queryKey: ["prefetched"], queryFn: async () => 20 });
      usePrefetchInfiniteQuery({
        queryKey: ["prefetched-inf"],
        queryFn: async () => 30,
        initialPageParam: 0,
        getNextPageParam: () => undefined,
      });
      restoringValue = useIsRestoring();
      const { reset } = useQueryErrorResetBoundary();
      reset();
      return null;
    }
    const mounted = await mount(
      client,
      h(
        IsRestoringProvider,
        { value: false },
        h(
          QueryErrorResetBoundary,
          null,
          h(React.Suspense, { fallback: "loading" }, h(SuspenseView), h(PrefetchView)),
        ),
      ),
    );
    assert.equal(mounted.container.textContent, "10-1-10");
    assert.equal(restoringValue, false);
    await mounted.unmount();
    client.clear();
  }

  // HydrationBoundary.
  {
    const server = makeClient();
    await server.prefetchQuery({ queryKey: ["hydrated"], queryFn: async () => ({ v: 7 }) });
    const state = dehydrate(server);
    const client = makeClient();
    function HydratedView() {
      const q = useQuery({
        queryKey: ["hydrated"],
        queryFn: async () => ({ v: 9 }),
        staleTime: Infinity,
      });
      return h("b", null, String(q.data?.v ?? ""));
    }
    const mounted = await mount(client, h(HydrationBoundary, { state }, h(HydratedView)));
    assert.equal(mounted.container.textContent, "7");
    await mounted.unmount();
    client.clear();
    server.clear();
  }
} finally {
  dom.window.close();
}
