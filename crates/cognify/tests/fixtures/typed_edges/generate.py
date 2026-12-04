#!/usr/bin/env python3
"""Regenerate `typed_edges.json`, the ground truth for typed edge and
FromIdentity fields carried over a JSON graph schema (`x-cognee-edge`,
`x-cognee-from-identity`) in `crates/cognify/src/dynamic_graph.rs`.

The schema is what Python's own `graph_model_to_graph_schema` writes for the
`TeamGraph` model below (SDK-1408), i.e. what a Python client posts to
`/cognify` or `/remember`. The answer is fed through the same steps a remote
Python cognify runs: `resolve_graph_model` rebuilds the model,
`datapoint_model_to_basemodel` builds the prompt model (whose JSON schema is
recorded as `prompt_schema`), `content_graph_to_data_point` resolves the edge
rows, and `get_graph_from_model` gives the stored nodes and edges.

The `refusals` replay bad schemas through `resolve_graph_model` and then the
prompt model, recording the error, its status code, its message and the
`stage` that raised it. Only a `resolve_graph_model` refusal is a 400 in
Python's API: `/cognify` and `/remember` call it before the run starts. The
prompt model is built later, inside the pipeline's graph extraction, so a
`prompt model` refusal (an edge endpoint or a FromIdentity target without
exactly one identity field) errors the run although the error itself carries
a 400: a blocking `/cognify` answers HTTP 500, a blocking `/remember` answers
409 with the errored result (its data already stored), and a background run
ends errored. Rust refuses those up front with a 400, deliberately.

Run with a Python that has cognee (origin/dev 1a4862999 or later) importable:

    python3 generate.py > typed_edges.json

The Rust tests never derive an expectation from Rust code; they replay this file.
"""

import asyncio
import json
import logging
from typing import Annotated, Literal

logging.disable(logging.CRITICAL)

from cognee.infrastructure.engine import DataPoint, Edge, FromIdentity  # noqa: E402
from cognee.modules.graph.utils.get_graph_from_model import get_graph_from_model  # noqa: E402
from cognee.shared.graph_model_utils import (  # noqa: E402
    graph_model_to_graph_schema,
    resolve_graph_model,
)
from cognee.shared.llm_graph_model import (  # noqa: E402
    content_graph_to_data_point,
    datapoint_model_to_basemodel,
)


class Role(DataPoint):
    name: str
    metadata: dict = {"index_fields": ["name"], "identity_fields": ["name"]}


class Person(DataPoint):
    name: str
    role: Annotated[Role, FromIdentity()] | None = None
    metadata: dict = {"index_fields": ["name"], "identity_fields": ["name"]}


class Company(DataPoint):
    name: str
    metadata: dict = {"index_fields": ["name"], "identity_fields": ["name"]}


class Colleague(DataPoint):
    """A typed edge declared on a nested node, between nodes of its own class."""

    name: str
    works_with: list[Edge["Colleague", "Colleague"]] = []
    metadata: dict = {"index_fields": ["name"], "identity_fields": ["name"]}


class TeamGraph(DataPoint):
    people: list[Person] = []
    colleagues: list[Colleague] = []
    companies: list[Company] = []
    roles: list[Role] = []
    ties: list[Edge[Person, Person, Literal["friends_with", "married_to"]]] = []
    links: list[Edge[Person, Person, str]] = []
    works_at: list[Edge[Person, Company]] | None = None


ANSWER = {
    "people": [
        {"name": "Ann", "role": "Dev"},
        {"name": "Bob", "role": None},
        {"name": "Cy"},
    ],
    "colleagues": [
        {"name": "Dee", "works_with": [{"source": "Dee", "target": "Eve"}]},
        {"name": "Eve", "works_with": []},
    ],
    "companies": [{"name": "Acme"}],
    "roles": [{"name": "Dev"}],
    "ties": [
        {"source": "Ann", "target": "Bob", "relationship_type": "married_to"},
        # No Person named Ghost: skipped with a warning.
        {"source": "Ann", "target": "Ghost", "relationship_type": "friends_with"},
    ],
    "links": [
        # A free name goes through generate_edge_name.
        {"source": "Bob", "target": "Cy", "relationship_type": "Works With"},
        # Identity values are normalized like the ids: "ann" finds Ann.
        {"source": "cy", "target": "ann", "relationship_type": "Knows"},
    ],
    "works_at": [
        {"source": "Ann", "target": "Acme"},
        # Cy is a Person, not a Company: skipped.
        {"source": "Bob", "target": "Cy"},
    ],
}


def refusals(schema):
    def without(entry, key):
        copy = json.loads(json.dumps(schema))
        entry(copy).pop(key)
        return copy

    def edited(edit):
        copy = json.loads(json.dumps(schema))
        edit(copy)
        return copy

    cases = {
        "lowercase title": edited(lambda s: s.update(title="team_graph")),
        "non-ascii title": edited(lambda s: s.update(title="Équipe")),
        "missing title": without(lambda s: s, "title"),
        "defs not an object": edited(lambda s: s.update({"$defs": []})),
        "root not an object": {"title": "X", "type": "string"},
        "root without type or properties": {"title": "X"},
        "edge endpoint not a class": edited(
            lambda s: s["properties"]["ties"]["x-cognee-edge"].update(target="Ghost")
        ),
        "edge without target": edited(
            lambda s: s["properties"]["ties"]["x-cognee-edge"].pop("target")
        ),
        "edge keyword not an object": edited(
            lambda s: s["properties"]["ties"].update({"x-cognee-edge": "Person"})
        ),
        "reference to no class": edited(
            lambda s: s["$defs"]["Person"]["properties"]["role"].update(
                {"x-cognee-from-identity": "Ghost"}
            )
        ),
        "endpoint without one identity field": edited(
            lambda s: s["$defs"]["Company"]["properties"]["metadata"]["default"].update(
                identity_fields=["name", "id"]
            )
        ),
        # Role is only a FromIdentity target (Person.role), never an edge endpoint.
        "reference target without one identity field": edited(
            lambda s: s["$defs"]["Role"]["properties"]["metadata"]["default"].update(
                identity_fields=["name", "id"]
            )
        ),
    }
    out = {}
    for name, case in cases.items():
        stage = "resolve_graph_model"
        try:
            model = resolve_graph_model(case)
            # The prompt model is where an endpoint's or a FromIdentity
            # target's identity is checked, inside the pipeline.
            stage = "prompt model"
            datapoint_model_to_basemodel(model)
            out[name] = {"schema": case, "error": None}
        except Exception as error:  # noqa: BLE001 - the error is the record
            out[name] = {
                "schema": case,
                "stage": stage,
                "error": type(error).__name__,
                "status_code": getattr(error, "status_code", None),
                "message": getattr(error, "message", str(error)),
            }
    return out


async def main():
    schema = graph_model_to_graph_schema(TeamGraph)
    model = resolve_graph_model(json.loads(json.dumps(schema)))
    prompt = datapoint_model_to_basemodel(model)
    root = await content_graph_to_data_point(prompt.model_validate(ANSWER), model)
    nodes, edges = await get_graph_from_model(root)
    print(
        json.dumps(
            {
                "schema": schema,
                "answer": ANSWER,
                "prompt_schema": prompt.model_json_schema(),
                "nodes": sorted(
                    (
                        {"id": str(node.id), "type": type(node).__name__}
                        for node in nodes
                        if type(node).__name__ != "TeamGraph"
                    ),
                    key=lambda node: node["id"],
                ),
                "edges": sorted(
                    (
                        {
                            "source": str(source),
                            "target": str(target),
                            "relationship_name": name,
                            "relationship_type": properties.get("relationship_type"),
                        }
                        for source, target, name, properties in edges
                        if str(source) != str(root.id)
                    ),
                    key=lambda edge: (edge["source"], edge["target"], edge["relationship_name"]),
                ),
                "root_edges": sorted(
                    (name, str(target)) for source, target, name, _ in edges if str(source) == str(root.id)
                ),
                "refusals": refusals(schema),
            },
            indent=2,
            sort_keys=True,
            ensure_ascii=False,
        )
    )


asyncio.run(main())
