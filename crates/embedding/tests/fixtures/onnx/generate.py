"""Regenerate the tiny ONNX models the engine's padding tests run on.

    pip install onnx && python generate.py

Each takes the three BERT inputs and returns [batch, sequence, 2]: the token id
and the attention mask as floats. `echo_dynamic` accepts any sequence length,
`echo_fixed8` only 8, as a static-shape mobile export would.
"""

from pathlib import Path

from onnx import TensorProto, checker, helper, save

HERE = Path(__file__).parent


def build(name: str, sequence) -> None:
    names = ["input_ids", "attention_mask", "token_type_ids"]
    inputs = [
        helper.make_tensor_value_info(n, TensorProto.INT64, ["batch", sequence]) for n in names
    ]
    output = helper.make_tensor_value_info(
        "last_hidden_state", TensorProto.FLOAT, ["batch", sequence, 2]
    )
    axis = helper.make_tensor("axis", TensorProto.INT64, [1], [2])
    nodes = [
        # token_type_ids does not reach the output, but must stay an input
        helper.make_node("Sub", ["token_type_ids", "token_type_ids"], ["zero"]),
        helper.make_node("Add", ["input_ids", "zero"], ["ids"]),
        helper.make_node("Cast", ["ids"], ["ids_f"], to=TensorProto.FLOAT),
        helper.make_node("Cast", ["attention_mask"], ["mask_f"], to=TensorProto.FLOAT),
        helper.make_node("Unsqueeze", ["ids_f", "axis"], ["ids_3"]),
        helper.make_node("Unsqueeze", ["mask_f", "axis"], ["mask_3"]),
        helper.make_node("Concat", ["ids_3", "mask_3"], ["last_hidden_state"], axis=2),
    ]
    graph = helper.make_graph(nodes, name, inputs, [output], [axis])
    model = helper.make_model(graph, opset_imports=[helper.make_opsetid("", 13)], ir_version=8)
    checker.check_model(model)
    save(model, HERE / f"{name}.onnx")


build("echo_dynamic", "sequence")
build("echo_fixed8", 8)
