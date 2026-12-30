// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Tests: what is known about the code of installed packages, written in the
//! ways real packages are.

use std::path::Path;

use quark_protocol::{Language, lang::CompletionItem};

use crate::{Options, ProjectIndex, Source, util::Doc};

/// Packages below `site-packages`, each with something that makes its
/// results hard to know.
const PACKAGES: &[(&str, &str)] = &[
    // No annotations at all, like `requests`.
    (
        "http_lib/__init__.py",
        "from .api import get, fetch\nfrom .models import Reply\nfrom .sessions import Session\nimport os\n",
    ),
    (
        "http_lib/api.py",
        "from . import sessions

def request(method, url, **kwargs):
    \"\"\"Send it.

    :rtype: http_lib.Reply
    \"\"\"
    with sessions.Session() as session:
        return session.request(method=method, url=url, **kwargs)

def get(url, params=None, **kwargs):
    return request('get', url, params=params, **kwargs)

def fetch(url):
    \"\"\"Fetch it.

    Returns:
        Reply: what came back.
    \"\"\"
    from .models import Reply
    return _native(url)
",
    ),
    (
        "http_lib/models.py",
        "class Reply:
    def __init__(self):
        self.status_code = None

    def json(self):
        \"\"\"The body, decoded.\"\"\"
        return loads(self.text)
",
    ),
    (
        "http_lib/sessions.py",
        "from .models import Reply

class Base:
    def build(self):
        return Reply()

class Session(Base):
    def __init__(self):
        self.last = self.build()

    def __enter__(self):
        return self

    def build(self):
        reply = super().build()
        return reply

    def request(self, method, url):
        if not url:
            return False
        reply = self.build()
        reply = reply or None
        return reply
",
    ),
    // Overloads and type variables, like `pandas` and `sqlalchemy`.
    (
        "table_lib/__init__.py",
        "from typing import Generic, Literal, Iterable, TypeVar, overload, Iterator, Callable
from contextlib import contextmanager

T = TypeVar('T')

class Reader:
    def chunk(self): ...

class Frame:
    def head(self, n: int = 5) -> 'Frame': ...
    @overload
    def __getitem__(self, key: str) -> 'Column': ...
    @overload
    def __getitem__(self, key: list) -> 'Frame': ...
    def __getitem__(self, key): ...

class Column:
    def mean(self) -> float: ...

Lazy = Literal['lazy', 'later']

@overload
def read(path: str, *, iterator: Literal[True], mode: str = ...) -> Reader: ...
@overload
def read(path: str, *, mode: Lazy) -> Reader: ...
@overload
def read(path: str, *, iterator: Literal[False] = ..., mode: None = ...) -> Frame: ...
def read(path, *, iterator=False, mode=None): ...

def load(kind: type[T], key: int) -> T | None: ...
def first(items: Iterable[T]) -> T: ...
def apply(function: Callable[..., T]) -> T: ...

def split() -> tuple[Frame, Column]: ...

def same(value: Frame | Column):
    if not value:
        value = value.consolidated()
    return value

def untyped(first, second):
    return second

def half():
    frame, column = split()
    return frame

class Held(Generic[T]):
    def descending(self): ...
    @overload
    def __get__(self, instance: None, owner: type) -> 'Held[T]': ...
    @overload
    def __get__(self, instance: object, owner: type) -> T: ...
    def __get__(self, instance, owner): ...

class Accessor:
    def __init__(self, name, accessor): ...
    def __get__(self, instance, owner):
        return self.accessor(instance)

class Row:
    frame: Held[Frame]
    text = Accessor('text', Column)

class Client:
    def _hidden(self): ...
    def copy(self: T) -> T: ...
    async def __aenter__(self: T) -> T: ...
    async def ask(self) -> Frame: ...

@contextmanager
def opened(path: str) -> Iterator[Frame]:
    yield Frame()

@contextmanager
def quick(path):
    frame = Frame()
    yield frame
",
    ),
    (
        "table_lib/extra.py",
        "class Extra: ...\ndef _hidden(): ...\n",
    ),
    // Compiled, with a stub beside the module that documents it.
    (
        "fast_lib/__init__.pyi",
        "from .core import solve as solve\n",
    ),
    (
        "fast_lib/core.pyi",
        "class Answer:\n    def value(self) -> int: ...\ndef solve(x: float) -> Answer: ...\n",
    ),
    (
        "fast_lib/core.py",
        "class Answer:\n    def value(self):\n        \"\"\"The number itself.\"\"\"\ndef solve(x):\n    \"\"\"Solve it.\"\"\"\n",
    ),
];

struct Project {
    dir: tempfile::TempDir,
    index: ProjectIndex,
}

impl Project {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let site = dir.path().join(".venv/lib/python3.13/site-packages");
        for (path, text) in PACKAGES {
            let path = site.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let index = ProjectIndex::new();
        index.set_root(Some(dir.path().to_path_buf()));
        Self { dir, index }
    }

    fn complete(&self, marked: &str) -> Vec<CompletionItem> {
        complete(self.dir.path(), &self.index, marked)
    }

    /// Whether `member` is offered after the last dot of `code`.
    #[track_caller]
    fn offers(&self, code: &str, member: &str) {
        let items = self.complete(&format!("{code}.|"));
        // An unknown value offers only the words of the document, which are
        // of no kind in particular.
        let found = items.iter().any(|item| {
            item.label == member && item.kind != Some(quark_protocol::lang::SymbolKind::Text)
        });
        let labels: Vec<&str> = items.iter().map(|item| item.label.as_str()).collect();
        assert!(found, "`{code}.{member}` is not offered, only {labels:?}");
    }
}

fn complete(root: &Path, index: &ProjectIndex, marked: &str) -> Vec<CompletionItem> {
    let offset = marked.find('|').expect("a cursor");
    let text = marked.replacen('|', "", 1);
    let path = root.join("main.py");
    let source = Source {
        path: &path,
        text: &text,
        language: Language::Python,
        root: Some(root),
    };
    let pos = Doc::new(&text).pos(offset);
    for _ in 0..200 {
        let list = crate::completions(&source, pos, index, &Options::default());
        if !list.incomplete {
            return list.items;
        }
    }
    panic!("the list never became complete");
}

#[test]
fn functions_without_annotations_say_what_they_return() {
    let project = Project::new();
    let with = |code: &str| format!("import http_lib\n{code}");
    project.offers(&with("http_lib.Session().request('get', 'x')"), "json");
    project.offers(&with("http_lib.get('x')"), "json");
    project.offers(&with("reply = http_lib.get('x')\nreply"), "status_code");
    project.offers(&with("http_lib.Session().last"), "json");
    // Only the documentation knows.
    project.offers(
        "from http_lib.api import fetch, Reply\nfrom http_lib.api import request\nrequest('get', 'x')",
        "json",
    );
}

#[test]
fn overloads_are_chosen_by_the_arguments() {
    let project = Project::new();
    let with = |code: &str| format!("import table_lib as t\n{code}");
    project.offers(&with("t.read('a.csv')"), "head");
    project.offers(&with("t.read('a.csv', iterator=False)"), "head");
    project.offers(&with("t.read('a.csv', iterator=True)"), "chunk");
    project.offers(&with("t.read('a.csv', mode='later')"), "chunk");
    project.offers(&with("t.read('a.csv')['price']"), "mean");
    project.offers(&with("t.read('a.csv')[['price', 'size']]"), "head");
    // The standard library is full of them.
    project.offers("open('a', 'rb')", "peek");
    project.offers("open('a')", "reconfigure");
}

#[test]
fn type_variables_follow_the_arguments() {
    let project = Project::new();
    let with = |code: &str| format!("import table_lib as t\n{code}");
    project.offers(&with("t.load(t.Column, 1)"), "mean");
    project.offers(&with("t.first([t.Column()])"), "mean");
    project.offers(&with("t.apply(t.Frame)"), "head");
}

#[test]
fn generators_can_be_context_managers() {
    let project = Project::new();
    for name in ["opened", "quick"] {
        project.offers(
            &format!("import table_lib as t\nwith t.{name}('a') as frame:\n    frame"),
            "head",
        );
    }
}

#[test]
fn values_are_followed_through_unpackings() {
    let project = Project::new();
    let with = |code: &str| format!("import table_lib as t\n{code}");
    for code in [
        "frame, column = t.split()\nframe",
        "for i, frame in enumerate([t.Frame()]):\n    frame",
        "for name, frame in {'a': t.Frame()}.items():\n    frame",
        "for column, frame in zip([t.Column()], [t.Frame()]):\n    frame",
        "for frame, *rest in [t.split()]:\n    frame",
        "names = [frame for i, frame in enumerate([t.Frame()]) if frame",
        "t.half()",
    ] {
        project.offers(&with(code), "head");
    }
    project.offers(&with("frame, column = t.split()\ncolumn"), "mean");
    // However long the expression is.
    let long = format!("frame = t.read('{}')\nframe", "a".repeat(400));
    project.offers(&with(&long), "head");
}

#[test]
fn bodies_see_what_they_are_passed() {
    let project = Project::new();
    let with = |code: &str| format!("import table_lib as t\n{code}");
    project.offers(&with("t.same(t.Column())"), "mean");
    project.offers(&with("t.same(t.Frame())"), "head");
    project.offers(&with("t.untyped(1, t.Frame())"), "head");
}

#[test]
fn functions_that_call_each_other_come_to_an_end() {
    let project = Project::new();
    // Ends without an answer, and without running out of stack.
    let chain: String = (0..60)
        .map(|n| {
            format!(
                "def f{n}(x):\n    y = [f{}(x + x) or f{n}(y)]\n    return y\n",
                n + 1
            )
        })
        .collect();
    project.complete(&format!("{chain}f0(f0(1)).|"));
    let nested = format!("value = {}1{}\nvalue.|", "f(".repeat(150), ")".repeat(150));
    project.complete(&format!("def f(x):\n    return x\n{nested}"));
}

#[test]
fn comprehensions_say_what_they_hold() {
    let project = Project::new();
    let with = |code: &str| format!("import table_lib as t\n{code}");
    for code in [
        "[t.Frame() for _ in 'ab'][0]",
        "[frame for frame, column in [t.split()]][0]",
        "{name: t.Frame() for name in 'ab'}['a']",
        "next(frame for frame in [t.Frame()])",
        "frames = [t.Frame() for _ in 'ab']\nfor frame in frames:\n    frame",
    ] {
        project.offers(&with(code), "head");
    }
    project.offers(
        "names = [name.upper() for name in 'a b'.split()]\nnames[0]",
        "strip",
    );
}

#[test]
fn what_a_library_keeps_to_itself_comes_last() {
    let project = Project::new();
    let order = |marked: &str| -> Vec<String> {
        let mut items = project.complete(marked);
        items.sort_by_key(|item| item.sort_text.clone());
        items.into_iter().map(|item| item.label).collect()
    };
    let at = |names: &[String], name: &str| names.iter().position(|n| n == name).unwrap();
    let client = order("import table_lib as t\nt.Client().|");
    assert!(at(&client, "_hidden") > at(&client, "ask"), "{client:?}");
    // One's own private names are as good as any.
    let own = order("class A:\n    _state = 1\n    def go(self):\n        self.|\n");
    assert_eq!(&own[..2], ["go", "_state"], "{own:?}");
}

#[test]
fn descriptors_give_what_they_hold() {
    let project = Project::new();
    let with = |code: &str| format!("import table_lib as t\n{code}");
    project.offers(&with("t.Row().frame"), "head");
    project.offers(&with("t.Row.frame"), "descending");
    project.offers(&with("t.Row().text"), "mean");
}

#[test]
fn a_receiver_can_be_a_type_variable() {
    let project = Project::new();
    let with = |code: &str| format!("import table_lib as t\n{code}");
    project.offers(&with("t.Client().copy()"), "ask");
    project.offers(
        &with("async def f():\n    async with t.Client() as client:\n        client"),
        "ask",
    );
    project.offers(
        &with("async def f():\n    async with t.Client() as client:\n        answer = await client.ask()\n        answer"),
        "head",
    );
}

#[test]
fn stubs_are_documented_by_their_modules() {
    let project = Project::new();
    let items = project.complete("import fast_lib\nfast_lib.solve(1.0).|");
    let value = items.iter().find(|item| item.label == "value").unwrap();
    assert_eq!(value.documentation.as_deref(), Some("The number itself."));
}

#[test]
fn installed_packages_are_searched_for_names() {
    let project = Project::new();
    let from = |marked: &str, label: &str| -> Vec<String> {
        project
            .complete(marked)
            .into_iter()
            .filter(|item| item.label == label && !item.additional_edits.is_empty())
            .filter_map(|item| item.detail)
            .collect()
    };
    assert_eq!(from("Sess|", "Session"), ["from http_lib"]);
    assert_eq!(from("Fram|", "Frame"), ["from table_lib"]);
    assert_eq!(from("solv|", "solve"), ["from fast_lib"]);
    // Inside a package only once it is in use.
    assert!(from("Extr|", "Extra").is_empty());
    assert_eq!(
        from("import table_lib\nExtr|", "Extra"),
        ["from table_lib.extra"]
    );
    // What a package uses itself is not its own.
    assert!(!from("Iterab|", "Iterable").contains(&"from table_lib".to_owned()));
}

/// The same for real packages, where an environment with them is at hand:
/// `QUARK_TEST_VENV` names a folder with a `.venv` in it.
#[test]
fn real_packages() {
    let Some(root) = std::env::var_os("QUARK_TEST_VENV").map(std::path::PathBuf::from) else {
        eprintln!("skipped: QUARK_TEST_VENV does not name a project with packages installed");
        return;
    };
    let index = ProjectIndex::new();
    index.set_root(Some(root.clone()));
    let started = std::time::Instant::now();
    index.warm(&root);
    eprintln!("read ahead in {:?}", started.elapsed());
    let mut missing = Vec::new();
    for (code, member) in [
        ("import requests\nrequests.get('x')", "json"),
        (
            "import requests\nr = requests.Session().post('x')\nr",
            "status_code",
        ),
        ("import httpx\nhttpx.get('x')", "json"),
        (
            "import httpx\nasync def f():\n    async with httpx.AsyncClient() as c:\n        r = await c.get('x')\n        r",
            "json",
        ),
        ("import numpy as np\nnp", "linspace"),
        ("import numpy as np\nnp.array([1, 2])", "reshape"),
        ("import numpy as np\nnp.zeros((2, 2))", "shape"),
        ("import pandas as pd\npd.read_csv('a.csv')", "groupby"),
        (
            "import pandas as pd\ndf = pd.DataFrame()\ndf.groupby('a')",
            "agg",
        ),
        (
            "import pandas as pd\ndf = pd.DataFrame()\ndf.head()",
            "describe",
        ),
        ("from fastapi import FastAPI\napp = FastAPI()\napp", "get"),
        (
            "from flask import Flask\napp = Flask(__name__)\napp",
            "route",
        ),
        (
            "from pydantic import BaseModel\nclass A(BaseModel):\n    x: int\nA(x=1)",
            "model_dump",
        ),
        (
            "from pydantic import BaseModel\nclass A(BaseModel):\n    x: int\nA.model_validate({})",
            "x",
        ),
        (
            "from sqlalchemy.orm import Session\ndef f(s: Session):\n    s",
            "execute",
        ),
        ("from sqlalchemy import select\nselect(1)", "where"),
        ("import click\nclick", "command"),
        ("from rich.console import Console\nConsole()", "print"),
        (
            "from bs4 import BeautifulSoup\nBeautifulSoup('')",
            "find_all",
        ),
        ("import matplotlib.pyplot as plt\nplt", "plot"),
        (
            "import matplotlib.pyplot as plt\nfig, ax = plt.subplots()\nfig",
            "savefig",
        ),
        ("import matplotlib.pyplot as plt\nplt.figure()", "savefig"),
        ("from PIL import Image\nImage.open('a')", "resize"),
        ("import yaml\nyaml", "safe_load"),
        // Everyday code, a step or two further in.
        ("import requests\nrequests.get('x').headers", "get"),
        (
            "import requests\ns = requests.Session()\ns.headers",
            "update",
        ),
        ("import httpx\nwith httpx.Client() as c:\n    c", "post"),
        (
            "import pandas as pd\ndf = pd.DataFrame()\ndf['a']",
            "value_counts",
        ),
        (
            "import pandas as pd\ndf = pd.DataFrame()\ndf['a'].str",
            "upper",
        ),
        (
            "import pandas as pd\ndf = pd.DataFrame()\ndf[['a', 'b']]",
            "merge",
        ),
        (
            "import pandas as pd\ndf = pd.DataFrame()\ndf[df['a'] > 1]",
            "merge",
        ),
        (
            "import pandas as pd\ndf = pd.DataFrame()\nfor i, row in df.iterrows():\n    row",
            "to_dict",
        ),
        (
            "import pandas as pd\ndf = pd.DataFrame()\ndf.groupby('a')['b'].mean()",
            "head",
        ),
        ("import pandas as pd\npd.concat([pd.DataFrame()])", "head"),
        (
            "import pandas as pd\ndf = pd.DataFrame()\ndf.dropna().reset_index()",
            "merge",
        ),
        ("import pandas as pd\npd.to_datetime(pd.Series())", "dt"),
        ("import numpy as np\nnp.arange(3).mean()", "dtype"),
        (
            "import numpy as np\ntwice = np.arange(3) * 2\ntwice",
            "reshape",
        ),
        (
            "import numpy as np\nrng = np.random.default_rng()\nrng",
            "normal",
        ),
        ("import numpy as np\nnp.linalg", "norm"),
        (
            "import matplotlib.pyplot as plt\nfig, ax = plt.subplots()\nax",
            "set_title",
        ),
        (
            "from sqlalchemy import create_engine\nwith create_engine('').connect() as c:\n    c",
            "execute",
        ),
        (
            "from sqlalchemy import select\nfrom sqlalchemy.orm import Session\ndef f(s: Session):\n    s.scalars(select(1))",
            "all",
        ),
        ("from flask import request\nrequest", "args"),
        (
            "from fastapi import Request\ndef f(request: Request):\n    request.headers",
            "get",
        ),
        (
            "from bs4 import BeautifulSoup\nfor a in BeautifulSoup('').find_all('a'):\n    a",
            "get_text",
        ),
        ("from rich.table import Table\nt = Table()\nt", "add_row"),
        (
            "from PIL import Image\nwith Image.open('a') as i:\n    i",
            "resize",
        ),
        ("import re\nre.match('a', 'b')", "group"),
        ("import re\nfor m in re.finditer('a', 'b'):\n    m", "group"),
        (
            "from pathlib import Path\nPath('.').read_text()",
            "splitlines",
        ),
        (
            "from pathlib import Path\nfor p in Path('.').glob('*'):\n    p",
            "stem",
        ),
        ("import subprocess\nsubprocess.run(['a'])", "stdout"),
        ("import logging\nlogging.getLogger()", "info"),
        ("import argparse\nargparse.ArgumentParser()", "add_argument"),
        (
            "from datetime import datetime\ntook = datetime.now() - datetime.now()\ntook",
            "total_seconds",
        ),
        (
            "from collections import defaultdict\ndefaultdict(list)",
            "setdefault",
        ),
        (
            "with open('a') as f:\n    for line in f:\n        line",
            "strip",
        ),
        (
            "import csv\nwith open('a') as f:\n    csv.DictReader(f)",
            "fieldnames",
        ),
        ("import os\nos.environ.get('a', '')", "split"),
        ("names = ['a']\n[name.upper() for name in names]", "append"),
        ("names = ['a']\nsorted(names)[0]", "upper"),
        (
            "words = 'a b'.split()\nupper = [w.upper() for w in words]\nupper[0]",
            "strip",
        ),
        ("import asyncio\nasyncio.create_task(None)", "cancel"),
        (
            "import pandas as pd\ndf = pd.DataFrame()\ndf.groupby('a').mean()",
            "merge",
        ),
        (
            "from sqlalchemy.orm import DeclarativeBase, Mapped\nclass Base(DeclarativeBase): ...\nclass User(Base):\n    name: Mapped[str]\ndef f(u: User):\n    u.name",
            "upper",
        ),
        (
            "from sqlalchemy.orm import DeclarativeBase, Mapped\nclass Base(DeclarativeBase): ...\nclass User(Base):\n    name: Mapped[str]\nUser.name",
            "desc",
        ),
    ] {
        let started = std::time::Instant::now();
        let items = complete(&root, &index, &format!("{code}.|"));
        let took = started.elapsed();
        let found = items.iter().any(|item| {
            item.label == member && item.kind != Some(quark_protocol::lang::SymbolKind::Text)
        });
        let last = code.lines().last().unwrap_or_default().trim();
        eprintln!(
            "{} {took:>10.1?} {last}.{member}",
            if found { "ok  " } else { "MISS" }
        );
        if !found {
            missing.push(format!("{last}.{member}"));
        }
    }
    for (typed, label) in [
        ("DataFr", "DataFrame"),
        ("FastA", "FastAPI"),
        ("BaseMod", "BaseModel"),
        ("Beautiful", "BeautifulSoup"),
        ("import sqlalchemy\nSess", "Session"),
        ("APIRou", "APIRouter"),
    ] {
        let started = std::time::Instant::now();
        let found = complete(&root, &index, &format!("{typed}|"))
            .iter()
            .any(|item| item.label == label && !item.additional_edits.is_empty());
        eprintln!(
            "{} {:>10.1?} import {label}",
            if found { "ok  " } else { "MISS" },
            started.elapsed()
        );
        if !found {
            missing.push(format!("import of {label}"));
        }
    }
    assert!(missing.is_empty(), "not known: {missing:#?}");
}
