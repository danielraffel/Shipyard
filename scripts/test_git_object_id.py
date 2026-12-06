import unittest

from git_object_id import is_full_object_id


class GitObjectIdTests(unittest.TestCase):
    def test_accepts_sha1_and_sha256_lowercase_ids(self):
        self.assertTrue(is_full_object_id("a" * 40))
        self.assertTrue(is_full_object_id("b" * 64))

    def test_rejects_prefixes_uppercase_and_other_lengths(self):
        for value in ("a" * 39, "a" * 41, "a" * 63, "a" * 65, "A" * 40, "a" * 40 + "0"):
            with self.subTest(value=value):
                self.assertFalse(is_full_object_id(value))


if __name__ == "__main__":
    unittest.main()
