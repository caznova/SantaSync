import tempfile
import unittest
from pathlib import Path

import fixture


class PrivateImageTextTest(unittest.TestCase):
    def test_viewed_jpeg_carries_private_exif_and_xmp(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / 'src'
            fixture.create(root)
            jpeg = (root / fixture.COLD).read_bytes()
            # Markers must be real metadata, not just names in the scanner's list.
            self.assertTrue(b'PrivateExifDescriptionCedar730a' in jpeg)
            self.assertTrue(b'PrivateXmpTitleCedar730a' in jpeg)
