import Base
import ../Spec.bend as S
import ../Runtime.bend as R
import ./validation/ParentTableGraph.bend as G
import ./validation/IndexedValidation.bend as I
import ./validation/Frontier.bend as F

# In-process validation entry point compiled to C and linked into sifttext.
# Returns 2 for valid/preserved, 1 for reject, and 0 for malformed wire input.
def eval_full_graph(got: Maybe<&2, S.Graph>) -> U32:
  match got:
    case None{}:
      0
    case Some{g}:
      -equivalence = {I.valid_equivalent(g) : {I.valid(g) == S.valid(g) : Bool}}
      Bool.pick(U32, I.valid(g), 2, 1)

def eval_frontier_dense(dense: Bool, g: S.Graph, frontier: List<&2, Nat>) -> U32:
  match dense:
    case False{}:
      1
    case True{}:
      Bool.pick(U32, F.preserved(g, frontier), 2, 1)

def eval_frontier_graph(frontier: List<&2, Nat>, got: Maybe<&2, S.Graph>) -> U32:
  match got:
    case None{}:
      0
    case Some{S.Graph{+ns, roots, assets}}:
      # Native UUID encoding is dense; guard raw wire before table allocation.
      eval_frontier_dense(G.eligible(ns, List.length(&2, S.Node, ns)), S.Graph{ns, roots, assets}, frontier)

def eval_frontier_ids(got: Maybe<&2, R.IdRead>) -> U32:
  match got:
    case None{}:
      0
    case Some{R.IdRead{frontier, tail}}:
      eval_frontier_graph(frontier, R.graph(tail))

def eval_wire(words: List<&2, Nat>) -> U32:
  match words:
    case 1n <> tail:
      eval_full_graph(R.graph(tail))
    case 2n <> count <> tail:
      eval_frontier_ids(R.take_ids(count, tail))
    case other:
      0

def seed_words(+n: Nat) -> List<&2, Nat>:
  match n:
    case 0n:
      Nil{}
    case 1n+p:
      n <> seed_words(p)

def main() -> IO(Unit):
  do IO<Unit>:
    n : Nat <- IO.now()
    IO.exit(eval_wire(seed_words(n)))
