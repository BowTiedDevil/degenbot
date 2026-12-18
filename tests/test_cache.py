import copy
import pickle  # ruff: ignore[suspicious-pickle-import]
from typing import Any

from degenbot.types.concrete import BoundedCache, KeyedDefaultDict


def _zero(_key: object) -> int:
    return 0


def test_bounded_cache_max_items():
    bounded_cache: BoundedCache[Any, Any] = BoundedCache(max_items=5)
    bounded_cache[0] = "a"
    bounded_cache[1] = "b"
    bounded_cache[2] = "c"
    bounded_cache[3] = "d"
    bounded_cache[4] = "e"
    assert len(bounded_cache) == 5
    assert bounded_cache.keys() == {0, 1, 2, 3, 4}

    # Adding this element should cause the first to be removed
    bounded_cache[5] = "f"
    assert len(bounded_cache) == 5
    assert bounded_cache.keys() == {1, 2, 3, 4, 5}

    # This element already exists, so it should update the value
    bounded_cache[2] = "c"
    assert len(bounded_cache) == 5
    assert bounded_cache.keys() == {1, 2, 3, 4, 5}


def test_keyed_default_dict_copy_and_pickle_preserve_default_factory():
    original = KeyedDefaultDict(_zero)
    original[1] = 5
    restored = [
        copy.copy(original),
        copy.deepcopy(original),
        pickle.loads(pickle.dumps(original)),  # ruff: ignore[suspicious-pickle-usage]
    ]
    for copy_of in restored:
        assert copy_of[1] == 5
        assert copy_of[2] == 0
        assert copy_of.default_factory is _zero
