// Whether a complete CI run already passed with exactly these files (EDG-194).
//
// A run in which every job passed leaves an artifact named `tested-<tree>`: the
// tree of Git is the content, whatever the commit. `ci-plan.mjs` does not repeat the
// tests of such a tree. Any doubt repeats them: an error of the API is a "no", and so
// is a record of a fork, of another workflow, of a run for another tree or of one that
// did not end well. The artifact is gone after 14 days (`ci.yml`), because what is not
// in the tree, such as the image of the runner, changes with time.

const WORKFLOW = ".github/workflows/ci.yml";

/** The run that proves the tree, or why there is none. */
export async function provingRun({ get, repository, tree }) {
  const name = `tested-${tree}`;
  const { artifacts } = await get(
    `/repos/${repository}/actions/artifacts?name=${name}&per_page=20`,
  );
  for (const artifact of artifacts) {
    const from = artifact.workflow_run;
    if (artifact.name !== name || artifact.expired) continue;
    if (!from || from.head_repository_id !== from.repository_id) continue;
    const run = await get(`/repos/${repository}/actions/runs/${from.id}`);
    // The commit that the run was for has this very tree. A pull request that was
    // behind `main` tested another one, the merge, and proves nothing here.
    if (
      run.path === WORKFLOW &&
      run.conclusion === "success" &&
      run.head_commit?.tree_id === tree
    )
      return run.html_url;
  }
  return undefined;
}

/**
 * Whether the changes ask for a cache that no run on `main` wrote yet: other packages,
 * other features or another Rust. The cache of `main` is the one that every pull request
 * starts from. `packages` is the diff of the manifests and lockfiles, where only the
 * versions of the workspace, which each release changes, do not count.
 */
export function needsNewCache(packages, workflow) {
  return (
    /^[+-](?!version = "[^"]*"$|\+\+ |-- )/m.test(packages) ||
    /^[+-].*rust-toolchain@/m.test(workflow)
  );
}

/** Whether these files passed before: the reason of a yes or of a no. */
export async function testedBefore({ before, get, git, ref, repository }) {
  const tree = git("rev-parse", "HEAD^{tree}").trim();
  const run = await provingRun({ get, repository, tree });
  if (!run) return { passed: false, reason: `no complete run passed with the tree ${tree}` };
  if (ref === "refs/heads/main") {
    git("fetch", "--quiet", "--depth=1", "origin", before);
    const diff = (...paths) => git("diff", "-U0", before, "HEAD", "--", ...paths);
    if (needsNewCache(diff("*Cargo.lock", "*Cargo.toml"), diff(WORKFLOW)))
      return { passed: false, reason: "the cache of the pull requests needs a run on main" };
  }
  return { passed: true, reason: `the tree ${tree} passed in ${run}` };
}
