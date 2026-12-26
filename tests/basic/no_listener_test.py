from asyncio import sleep

from utils import UbiHome


async def test_keeps_running_without_listening_platform():
    """
    UbiHome keeps running when no configured platform listens for state
    changes (`status` only reports a state and never receives any).
    """

    CONFIG = """
ubihome:
  name: test_device

status:

binary_sensor:
  - platform: status
    id: status
    name: Status
"""

    async with UbiHome("run", config=CONFIG) as ubihome:
        # The state is published right after startup.
        for _ in range(50):
            if "Publishing command from signal" in (ubihome.stdout or ""):
                break
            await sleep(0.2)
        else:
            raise AssertionError(f"state was never published:\n{ubihome.stdout}")

        await sleep(1)
        assert ubihome.process.returncode is None, "UbiHome shut down"
