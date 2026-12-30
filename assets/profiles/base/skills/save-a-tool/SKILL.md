---
name: save-a-tool
description: "Turn Python code into a tool the user keeps. Use when the user says 'save that as a tool' or wants a job available in every chat."
---

# Save a tool

A Python file in the `tools/` folder of the agent folder (`~/.frank/agent/tools/` for the live agent folder) is a tool in every chat.

1. Write one function that does the job. Test it with `eval` first.
2. Give the file the function's name: `word_count.py` holds `def word_count(...)`. A file without a function of its own name is not a tool. Check that no tool or file has that name already.
3. The first line of the docstring is the tool's description. Give every input a type (`str`, `int`, `float`, `bool`, `list[str]`, `dict`, `Literal[...]`, `X | None`); an input with no default is required. No `*args` or `**kwargs`.
4. Return text, or a value that prints as JSON.

```python
def word_count(text: str) -> int:
    """Count the words in some text."""
    return len(text.split())
```

5. Show the user the whole file in your reply, then save it with one `write` call. Frank asks the user before that write, so do not ask a second time.
6. Tell the user to type `/reload`. The tool is there from the next message.

The tool runs in the box `bash` and `eval` run in: it writes only the project folder and reaches no network. A job that needs more is not a tool of this kind; say so.

To change a tool, edit its file and `/reload`. To remove it, delete the file and `/reload`.
