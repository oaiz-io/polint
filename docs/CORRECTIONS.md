# Corrections

polint cannot always tell from the code which function a call reaches. A
correction tells it. It adds an edge to the call graph of an installed
JavaScript or TypeScript package, or rejects one, and it carries its evidence.

Corrections live in files under `.polint/corrections/`. `polint check` reads
every `*.json` file there. There is nothing to configure. Without such a file
nothing changes.

```bash
polint corrections create node_modules/made-up-package --driver drivers/made-up.mjs
polint corrections create node_modules/made-up-package --verdicts review.json
polint corrections status
```

## Record a run

`create --driver` runs a script that uses the package, and writes down which
functions the package's calls reached.

```js
// drivers/made-up.mjs
import { order, parse } from "made-up-package";
order(parse("1.x"), parse("2.x"));
```

The driver is one `.mjs`, `.cjs` or `.js` file. It imports the package by the
name it is installed under, and can import what the package itself can import.
It cannot import other files of your repository. polint does not write drivers.

A recording proves that a call happens. It never proves that a call does not
happen, so it can only add edges. Calls without a call expression, such as a
getter or a conversion to a string, have no place in the file. polint counts
them and leaves them out.

### The sandbox

Package code only runs in a Docker container on your machine. If Docker or the
image is missing, polint says so and stops with exit code 2. Nothing runs
outside the container, and no option weakens it. polint never downloads the
image: the message gives the `docker pull` command to run once.

- The container has no network, no capabilities, no writable input and no
  variables of your environment. It runs as your user, or as nobody if you are
  root.
- It sees three things, read-only: the outermost `node_modules` around the
  package, the driver, and the recorder. Other packages in that directory are
  readable too. A link that leaves `node_modules` leads nowhere.
- It may use 2 CPUs, 4 GB of memory, 256 processes and 120 seconds. Output is
  limited to 64 MB.
- When something fails, polint removes the container and writes no file.

Recording was tried on Linux with a Docker daemon that runs as root. Windows,
macOS and rootless Docker were not tried. If the container cannot read the
inputs there, the run fails and writes nothing.

polint trusts the Docker of your machine. It refuses a `docker` program that
lies in the checked repository or in a `node_modules` directory, and a Docker
that runs on another machine.

The package runs in the same process as the recorder, so a hostile package could
invent calls. It can only name its own functions, and every edge it adds is
marked as one that may happen.

## Write down a review

`create --verdicts` turns a review by a person or an agent into a file. No
package code runs, and Docker is not needed.

```json
{
  "package": "made-up-package@1.4.0",
  "who": "review agent 7",
  "added": [
    {
      "call": "lib/visit.js:98:24",
      "target": "lib/alias.js:40:5",
      "evidence": "The visitor calls the function it was given in line 80."
    }
  ],
  "rejected": [
    {
      "call": "lib/range.js:71:9",
      "target": "lib/legacy.js:12:5",
      "evidence": "The branch above returns for every range."
    }
  ]
}
```

A position is `file:line:column` in the installed package, as polint prints it:
where the call expression or the function starts. Two calls of a chain such as
`make()()` start at the same place. Add the end then:
`file:line:column-line:column`. If a position fits no call or function, or more
than one, polint lists the ones it could mean and writes nothing.

`"kind": "callback"` marks an added edge where code outside the package calls the
target, as `items.map(target)` does.

## What a correction changes

| | What rules see |
|---|---|
| Added edge | An edge with precision `Conservative` and algorithm `Recorded` or `Reviewed`. |
| Rejected edge | No edge. The engine's own answer still has it. |

- The call is open in both cases: polint never says that it knows every target of
  a corrected call. `polint unknowns --cap calls` lists the call with the reason
  `changed_by_a_correction`.
- All views that read the call graph see the same corrected answer:
  `CallGraph`, `Calls`, `Events`, `ControlFlow` and `DataFlow`. A check in which
  no rule asks for call analysis matches events by their text only and reads no
  corrections.
- `CallGraph::engine_edges()` gives the edges the engine finds by itself, and
  `CallGraphEdge::correction` names the file an edge comes from.
- An added edge says who is called, not what happens to the values. A data-flow
  answer is therefore not complete while a correction is applied.
- What the engine already followed along a rejected edge, such as a callback that
  was passed to it, is not taken back.

## When a correction applies

polint matches the text of the code, never its position. It compares the
function around the call, the call, the target, and how many equal copies of
each there are. Code above them, or in a function nested in them, can change.

So a correction carries to the next release of the package if the code at that
place is the same. A rejection needs more, because a wrong one hides a real
call: the functions around the call, up to the top level of the file with its
imports, must be unchanged, and the engine must not claim the edge as exact.
What polint cannot see is a value that changes in another file.

`polint corrections status` says what became of each edge:

| State | Meaning |
|---|---|
| applied | It changed the call graph. |
| already found | The engine says the same without it. |
| out of date | The code changed, or other evidence is stronger. It is not used. The reason is listed. Review or record it again. |

A package that the check does not analyse is named once. Installed packages are
analysed with `package_graphs = true` or `entries` in `[languages.ts]`, see
[consumer setup](CONSUMER-SETUP.md). `polint check` prints one note for each file
with edges that are out of date. The note does not fail the run.

If files disagree about an edge, their order does not matter:

1. Evidence for exactly the installed version and sources beats older evidence.
2. A recording beats a rejection: the call did happen.
3. Two reviews that disagree cancel each other out.

Two installed copies of a package are matched apart.

## The file

One file holds what one run or one review says about one version of a package.
`create` writes it. The schema is
[polint-corrections-v1.json](schemas/polint-corrections-v1.json), and
`status --format json` follows
[polint-corrections-status-v1.json](schemas/polint-corrections-status-v1.json).

```json
{
  "version": 1,
  "schema": "https://raw.githubusercontent.com/oaiz-io/polint/main/docs/schemas/polint-corrections-v1.json",
  "polint": "0.7.3",
  "package": {
    "name": "made-up-package",
    "version": "1.4.0",
    "digest": "files:4b440773a4bb4beab63b388fe9f7ac342513976b1d4d20a31842adace5848a87"
  },
  "made_by": { "review": { "who": "review agent 7" } },
  "added": [
    {
      "call": {
        "in": {
          "file": "lib/range.js",
          "function": "order",
          "sha256": "0f50201cb7573506cbecee628e7ed1c7953ff7c1c4a648e5543e5913edd69929",
          "line": 280
        },
        "text": "check(m)",
        "sha256": "5c4e3b1d96e115efed3c87449213a4c54865e7406282f0f6152f27a4b02c7af1",
        "around": "6fa8872fb431c3c5cf9aaa71f4e1cec02e89f835e4877c5f95b4160d0872f2b6",
        "copy": 1,
        "of": 2,
        "line": 281
      },
      "target": {
        "file": "lib/range.js",
        "function": "check",
        "sha256": "3fb1484489b965b18dca34f952ac5969fe604f2b77110fa6e196abd73de57b98",
        "line": 278
      },
      "evidence": "Read both: check is declared once and never reassigned."
    }
  ],
  "rejected": []
}
```

`line` and `text` are for people and are never used to match. Both ends of an
edge are paths inside the one package. A file that polint cannot read in full is
not used at all, and `check` says why. The limits are 16 MB for one file, 64 MB
and 256 files in all, and 200,000 edges over all installed copies. Over a total
limit no correction is used.

Files are not merged or cleaned up. Delete a file, or create it again with
`--force`, when its edges are out of date.
